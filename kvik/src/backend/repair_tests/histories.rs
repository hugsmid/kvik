//! The hand-written histories of `model/tests/self_repair.rs` and `folds.rs`. Every step compares the store with the
//! model; each case adds the state its history exists for.

use km::engine::{CompactionCrash, Fault, ManifestOp, ManifestRecord, WriteOutcome};
use km::recovery::{LossCause as ModelCause, MarkState as ModelMark};
use km::types::DAY;

use super::*;
use crate::WriteError;

const RESTORED: LossState = LossState::Closed(Closed::Restored { positions: 3 });
const RESEND_ENDED: LossState = LossState::Closed(Closed::ResendEnded);
const OPERATOR: LossState = LossState::Closed(Closed::Operator);

fn awaits_resend(s: LossState) -> bool {
    matches!(s, LossState::AwaitingResend { .. })
}

/// A corrupt sealed segment with no copy: its loss is recorded at once.
fn lost_without_copy(repair: RepairConfig) -> (Pair, FileId, Vec<P>) {
    let mut p = Pair::new(repair);
    let (f, at) = p.segment();
    p.damage(f);
    (p, f, at)
}

/// An uploaded segment, its hot copy kept or not, lost by the bucket.
fn lost_in_bucket(local: bool) -> (Pair, FileId, Vec<P>) {
    let mut p = Pair::new(RepairConfig::default());
    let (f, at) = p.segment();
    p.upload();
    if !local {
        p.evict(f);
    }
    p.lose(f);
    (p, f, at)
}

/// A segment with a copy in the bucket, damaged while the store was stopped, after the start.
fn copying(p: &mut Pair) -> (FileId, Vec<P>) {
    let (f, at) = p.segment();
    p.upload();
    p.crash();
    p.damage(f);
    assert_eq!(p.state(), LossState::Found);
    p.restart();
    assert_eq!(p.state(), LossState::Copying);
    (f, at)
}

#[test]
fn a_loss_closes_when_the_wait_passes() {
    let (mut p, _, at) = lost_without_copy(RepairConfig::default());
    let until = Timestamp(p.twin.wall + 24 * HOUR);
    assert_eq!(p.state(), LossState::AwaitingResend { until });
    assert_eq!(p.store.repairs().next().unwrap().identity, pos(at[0]));
    p.advance(24 * HOUR - SECOND);
    assert_eq!(p.tick(), 0);
    p.advance(SECOND);
    assert_eq!(p.store.repairs().next(), None);
    assert_eq!(p.tick(), 1);
    assert_eq!(p.state(), RESEND_ENDED);
    assert!(p.healthy());
    assert_eq!(p.alerting().len(), 1);
    assert_eq!(p.tick(), 0);
    p.restart();
    assert_eq!(p.state(), RESEND_ENDED);
}

#[test]
fn repair_done_ends_the_resend_stage() {
    let (mut p, _, at) = lost_without_copy(RepairConfig::default());
    p.repair_done(P::new(0, 999));
    assert!(awaits_resend(p.state()));
    p.repair_done(at[0]);
    assert_eq!(p.state(), RESEND_ENDED);
    p.repair_done(at[0]);
}

#[test]
fn a_loss_closes_at_once_when_nothing_listens() {
    let (mut p, ..) = lost_without_copy(RepairConfig::default().resend_wait(Duration::ZERO));
    assert_eq!(p.store.repairs().next(), None);
    assert_eq!(p.tick(), 1);
    assert_eq!(p.state(), RESEND_ENDED);
}

#[test]
fn manual_acknowledgement_waits_for_an_operator() {
    let (mut p, _, at) = lost_without_copy(manual());
    p.repair_done(at[0]);
    assert_eq!(p.state(), LossState::AwaitingOperator);
    assert_eq!(p.tick(), 0);
    p.restart();
    assert!(awaits_resend(p.state()), "Q-243");
    p.advance(DAY);
    assert_eq!(p.state(), LossState::AwaitingOperator);
    assert_eq!(p.tick(), 0);
    p.acknowledge_losses(&[at[0]]);
    assert_eq!(p.state(), OPERATOR);
    assert!(p.healthy() && p.store.attention().is_empty());
}

#[test]
fn a_recorded_loss_is_restored_in_full_from_its_copy() {
    let mut p = Pair::new(RepairConfig::default());
    let (f, _) = copying(&mut p);
    assert_eq!(p.store.repairs().next(), None);
    assert_eq!(p.tick(), 0);
    assert!(matches!(p.store.health(), Health::ReadOnly { .. }));
    assert!(!p.alerting()[0].repaired);
    assert!(p.restore(f));
    assert_eq!(p.state(), RESTORED);
    assert!(p.healthy() && p.alerting()[0].repaired);
    p.restart();
}

#[test]
fn a_repaired_corruption_alerts_until_it_is_seen() {
    let mut p = Pair::new(RepairConfig::default());
    let (f, _) = p.segment();
    p.upload();
    p.damage(f);
    assert!(p.restore(f));
    assert!(p.store.losses().is_empty() && p.healthy());
    p.restart();
    p.advance(40 * DAY);
    assert_eq!(p.alerting().len(), 1);
    p.acknowledge_every_corruption();
    assert!(p.store.attention().is_empty());
    p.acknowledge_every_corruption();
}

#[test]
fn repeated_corruption_makes_the_storage_suspect() {
    let mut p = Pair::new(RepairConfig::default());
    let ((f, _), (g, _)) = (p.segment(), p.segment());
    p.upload();
    p.damage(f);
    p.restore(f);
    p.acknowledge_every_corruption();
    assert_eq!(p.suspect(), None);
    p.advance(29 * DAY);
    p.damage(g);
    p.restore(g);
    p.acknowledge_every_corruption();
    assert_eq!(p.suspect(), Some(2));
    assert!(p.alerting().is_empty() && !p.healthy());
    p.advance(2 * DAY);
    assert_eq!(p.suspect(), None);
    assert!(p.healthy());
}

#[test]
fn a_second_finding_of_one_file_alerts_and_counts() {
    let mut p = Pair::new(RepairConfig::default());
    let (f, _) = p.segment();
    p.upload();
    p.damage(f);
    p.restore(f);
    p.advance(7 * DAY);
    p.damage(f);
    let repaired: Vec<bool> = p.alerting().iter().map(|c| c.repaired).collect();
    assert_eq!(repaired, [true, false], "only the latest finding stands");
    p.restore(f);
    assert_eq!(p.suspect(), Some(2));
    p.restart();
    p.acknowledge_every_corruption();
    assert_eq!(p.suspect(), Some(2));
}

#[test]
fn a_finding_made_while_stopped_is_recorded_by_the_start() {
    let mut p = Pair::new(RepairConfig::default());
    let (f, _) = p.segment();
    p.upload();
    p.damage(f);
    p.restore(f);
    p.acknowledge_every_corruption();
    p.crash();
    p.damage(f);
    let found = &p.alerting()[0];
    assert!(matches!(found.id, CorruptionId::File { epoch: None, .. }));
    assert_eq!(found.found_at, Timestamp(0));
    p.advance(HOUR);
    p.restart();
    let found = &p.alerting()[0];
    assert!(matches!(
        found.id,
        CorruptionId::File { epoch: Some(_), .. }
    ));
    assert_eq!(found.found_at, Timestamp(p.twin.wall));
    assert_eq!(p.suspect(), Some(2));
}

#[test]
fn a_finding_made_while_stopped_with_no_copy() {
    let mut p = Pair::new(RepairConfig::default());
    let (f, _) = p.segment();
    p.crash();
    p.damage(f);
    p.restart();
    assert!(awaits_resend(p.state()));
}

#[test]
fn an_object_lost_in_the_bucket_with_no_local_copy_is_a_loss() {
    let (mut p, f, _) = lost_in_bucket(false);
    p.both(|m| m.disk.bucket.reachable = false);
    assert_eq!(p.judge(), []);
    p.both(|m| m.disk.bucket.reachable = true);
    for _ in 0..3 {
        assert_eq!(p.check_bucket(), []);
        p.advance(20 * SECOND);
    }
    p.restart();
    assert_eq!(p.check_bucket(), []);
    p.advance(10 * MINUTE);
    assert_eq!(p.check_bucket(), []);
    p.advance(MINUTE);
    assert_eq!(p.check_bucket(), [f]);
    assert_eq!(p.store.losses()[0].cause, crate::LossCause::LostInBucket);
    assert!(awaits_resend(p.state()) && !p.alerting()[0].repaired);
    assert_eq!(p.check_bucket(), []);
}

#[test]
fn an_object_lost_in_the_bucket_with_a_local_copy_is_uploaded_again() {
    let (mut p, f, _) = lost_in_bucket(true);
    assert_eq!(p.judge(), [f]);
    assert!(p.store.losses().is_empty() && p.healthy());
    assert!(p.alerting()[0].repaired);
}

#[test]
fn a_closed_loss_stays_closed_when_its_copy_appears() {
    let (mut p, f, _) = lost_in_bucket(false);
    p.judge();
    p.advance(DAY);
    assert_eq!(p.tick(), 1);
    p.find(f);
    p.check_bucket();
    assert_eq!(p.state(), RESEND_ENDED);
    p.restart();
    assert!(p.healthy());
}

#[test]
fn a_closed_loss_is_not_restored_from_a_copy_found_later() {
    let mut p = Pair::new(RepairConfig::default());
    let (f, _) = p.segment();
    p.upload();
    p.lose(f);
    p.damage(f);
    assert_eq!(p.judge(), [f]);
    p.advance(DAY);
    assert_eq!(p.tick(), 1);
    p.find(f);
    p.check_bucket();
    assert!(!p.restore(f), "Q-246");
    assert_eq!((p.state(), p.suspect()), (RESEND_ENDED, Some(2)));
    p.crash();
    p.restart();
    p.advance(40 * DAY);
    assert!(p.healthy());
}

#[test]
fn stage_1_waits_for_the_lost_object_rule() {
    let mut p = Pair::new(RepairConfig::default());
    let (f, _) = p.segment();
    p.upload();
    p.lose(f);
    p.damage(f);
    p.check_bucket();
    assert!(p.store.losses().is_empty());
    assert!(matches!(p.store.health(), Health::ReadOnly { .. }));
    p.find(f);
    assert!(p.restore(f) && p.healthy());
}

#[test]
fn no_copy_is_swapped_in_while_the_store_is_stopped() {
    let mut p = Pair::new(RepairConfig::default());
    let (f, _) = p.segment();
    p.upload();
    p.crash();
    p.damage(f);
    assert!(!p.restore(f));
    p.restart();
    assert!(p.restore(f));
    p.advance(DAY);
    assert_eq!(p.tick(), 0);
    assert_eq!(p.state(), RESTORED);
}

#[test]
fn a_loss_restored_and_damaged_again_with_its_copy_gone_is_open_again() {
    let mut p = Pair::new(RepairConfig::default());
    let (f, _) = copying(&mut p);
    p.restore(f);
    p.acknowledge_every_corruption();
    p.advance(7 * DAY);
    p.lose(f);
    p.damage(f);
    assert_eq!(p.state(), RESTORED);
    assert_eq!(p.judge(), [f]);
    assert!(awaits_resend(p.state()));
    assert_eq!(p.alerting().len(), 2);
    p.crash();
    p.restart();
}

#[test]
fn a_loss_restored_and_lost_again_is_open_again() {
    let (mut p, f, _) = lost_in_bucket(false);
    p.judge();
    p.find(f);
    p.check_bucket();
    assert_eq!(p.state(), RESTORED);
    assert!(p.healthy());
    p.acknowledge_every_corruption();
    p.advance(7 * DAY);
    p.lose(f);
    p.judge();
    assert!(awaits_resend(p.state()));
    p.crash();
    p.restart();
    p.find(f);
    p.check_bucket();
    assert_eq!(p.state(), RESTORED);
}

#[test]
fn a_loss_lost_again_and_closed_stays_closed_when_its_object_answers() {
    let (mut p, f, _) = lost_in_bucket(false);
    p.judge();
    p.find(f);
    p.check_bucket();
    p.advance(7 * DAY);
    p.lose(f);
    p.judge();
    p.advance(DAY);
    assert_eq!(p.tick(), 1);
    p.find(f);
    p.check_bucket();
    assert_eq!(p.state(), RESEND_ENDED);
}

#[test]
fn a_copy_swapped_in_after_its_object_was_judged_lost_is_watched_again() {
    let mut p = Pair::new(RepairConfig::default());
    let (f, _) = p.segment();
    p.upload();
    p.damage(f);
    p.lose(f);
    p.judge();
    p.find(f);
    assert!(p.restore(f));
    p.evict(f);
    p.lose(f);
    assert_eq!(p.judge(), [f]);
    assert!(awaits_resend(p.state()));
}

#[test]
fn adjacent_segments_found_while_stopped_keep_a_loss_each() {
    let mut p = Pair::new(RepairConfig::default());
    let ((f, a), (g, b)) = (p.segment(), p.segment());
    p.upload();
    for _ in 0..2 {
        p.crash();
        p.damage(f);
        p.damage(g);
        p.restart();
        let ids: Vec<_> = p.store.losses().iter().map(|l| l.identity).collect();
        assert_eq!(ids, [pos(a[0]), pos(b[0])]);
        assert!(p.restore(f) && p.restore(g));
    }
}

#[test]
fn an_operator_does_not_close_a_loss_whose_copy_is_coming() {
    let mut p = Pair::new(RepairConfig::default());
    let (f, at) = copying(&mut p);
    p.acknowledge_losses(&[at[0]]);
    assert_eq!(p.state(), LossState::Copying, "Q-248");
    assert!(p.alerting().is_empty());
    p.restore(f);
    assert_eq!(p.state(), RESTORED);
}

/// Three batches of a fact each in the open segment.
fn batches(p: &mut Pair) {
    let s = p.series;
    for i in 0..3 {
        p.both(|m| {
            m.ingest(vec![ModelReading::num(s, m.wall + i * SECOND, 1.0)])
                .unwrap()
                .positions
        });
    }
}

/// The second of three batches is damaged while stopped.
fn found_by_a_start() -> Pair {
    let mut p = Pair::new(RepairConfig::default());
    batches(&mut p);
    p.crash();
    p.both(|m| {
        let active = m.disk.active.unwrap();
        m.corrupt_open_batch(m.disk.files[&active].batches.len() - 2)
            .unwrap();
    });
    p.restart();
    p
}

#[test]
fn a_region_a_start_finds_alerts_by_its_loss() {
    let mut p = found_by_a_start();
    let l = p.store.losses().remove(0);
    let alert = p.alerting().remove(0);
    assert_eq!(alert.id, CorruptionId::Range(l.identity));
    assert_eq!((alert.loss, alert.repaired), (Some(l.identity), false));
    p.acknowledge_losses(&[mpos(l.identity)]);
    assert_eq!(p.state(), OPERATOR);
    assert!(p.store.attention().is_empty());
}

#[test]
fn a_truncated_tail_is_no_corruption_and_a_possible_loss_has_no_state() {
    let mut p = Pair::new(RepairConfig::default());
    p.both(|m| m.config.mark_sync = km::engine::MarkSync::Timed);
    batches(&mut p);
    p.crash();
    p.both(|m| {
        m.lose_mark(ModelMark::Missing).unwrap();
        m.power_loss_losing(2)
    });
    p.restart();
    let losses = p.store.losses();
    let possible = losses
        .iter()
        .find(|l| l.kind == crate::LossKind::PossibleLoss)
        .unwrap();
    assert_eq!((possible.state, possible.acknowledged), (None, false));
    assert_eq!(possible.mark_state, crate::MarkState::Missing);
    assert!(p.store.attention().is_empty());
}

/// Appends a lost-range record, as a start that found the range would.
fn lost(p: &mut Pair, identity: P, from: P, to: P) {
    p.both(|m| {
        let epoch = m.disk.latest_epoch() + 1;
        m.disk.manifest.push(ManifestRecord {
            epoch,
            at: m.wall,
            op: ManifestOp::LostRange {
                from,
                to,
                identity,
                cause: ModelCause::Corruption,
                stamp: None,
            },
        });
    });
}

#[test]
fn a_restart_or_growth_counts_a_corruption_once() {
    let mut p = found_by_a_start();
    p.restart();
    let l = p.twin.losses().remove(0);
    let (first, last) = (l.first.unwrap(), l.last.unwrap());
    for to in [last, last.next()] {
        lost(&mut p, l.identity, first, to);
        p.restart();
        assert_eq!((p.alerting().len(), p.suspect()), (1, None));
    }
    p.acknowledge_corruptions(&[Corruption::Range(l.identity)]);
    assert!(p.store.attention().is_empty());
}

#[test]
fn a_loss_grown_after_its_segment_s_finding_keeps_its_own_corruption() {
    let mut p = Pair::new(RepairConfig::default());
    let (f, at) = p.segment();
    p.upload();
    lost(&mut p, at[0], at[0], at[1]);
    p.damage(f);
    let own = CorruptionId::Range(pos(at[0]));
    let shown = |p: &Pair| -> Vec<_> { p.alerting().iter().map(|c| (c.id, c.loss)).collect() };
    let before = shown(&p);
    assert_eq!(before.len(), 2);
    assert!(before.contains(&(own, Some(pos(at[0])))), "{before:?}");
    for to in [at[1], at[2]] {
        lost(&mut p, at[0], at[0], to);
        p.restart();
        let after = shown(&p);
        assert!(after.iter().map(|c| c.0).eq(before.iter().map(|c| c.0)));
        assert!(after.iter().all(|c| c.1 == Some(pos(at[0]))), "{after:?}");
        assert_eq!(p.suspect(), Some(2));
    }
    p.acknowledge_losses(&[at[0]]);
    assert!(p.alerting().is_empty());
}

#[test]
fn a_finding_two_losses_share_names_the_last_and_is_seen_with_it() {
    for order in [[0, 2], [2, 0]] {
        let mut p = Pair::new(RepairConfig::default());
        let (f, at) = p.segment();
        p.upload();
        p.damage(f);
        for i in [0, 2] {
            lost(&mut p, at[i], at[i], at[i]);
        }
        for i in order {
            let named: Vec<_> = p.alerting().iter().map(|c| c.loss).collect();
            let seen = i == 0 && order[0] == 2;
            assert_eq!(named.len(), usize::from(!seen));
            assert!(named.iter().all(|l| *l == Some(pos(at[2]))), "{named:?}");
            p.acknowledge_losses(&[at[i]]);
        }
        assert!(p.alerting().is_empty());
    }
}

fn at(n: u64) -> P {
    P::new(0, n)
}

/// Two recorded losses, 8..=9 and 10..=11.
fn two_ranges() -> Pair {
    let mut p = Pair::new(RepairConfig::default());
    lost(&mut p, at(8), at(8), at(9));
    lost(&mut p, at(10), at(10), at(11));
    p.restart();
    p
}

#[test]
fn an_absorbed_identity_keeps_its_corruption_and_the_count() {
    let mut p = two_ranges();
    assert_eq!(p.suspect(), Some(2));
    lost(&mut p, at(8), at(8), at(11));
    p.restart();
    let l = p.store.losses().remove(0);
    assert_eq!((l.identity, l.absorbed), (pos(at(8)), vec![pos(at(10))]));
    assert_eq!((p.alerting().len(), p.suspect()), (2, Some(2)));
    p.acknowledge_losses(&[at(8)]);
    assert_eq!((p.alerting().len(), p.suspect()), (0, Some(2)));
}

#[test]
fn acknowledgements_of_two_losses_carry_over_a_bridge() {
    let mut p = two_ranges();
    p.acknowledge_losses(&[at(8), at(10)]);
    lost(&mut p, at(8), at(8), at(11));
    p.restart();
    assert!(p.store.losses()[0].acknowledged);
    p.acknowledge_losses(&[at(10)]);
}

#[test]
fn an_absorbed_identity_acknowledges_nothing() {
    let mut p = two_ranges();
    p.acknowledge_losses(&[at(8)]);
    lost(&mut p, at(8), at(8), at(11));
    p.restart();
    p.acknowledge_losses(&[at(10)]);
    assert!(!p.store.losses()[0].acknowledged);
    p.acknowledge_losses(&[at(8)]);
    assert!(p.store.losses()[0].acknowledged);
}

/// The open and the calls of a store that cannot write.
#[test]
fn a_drill_opens_and_refuses_the_repair_calls() {
    let (mut p, f, at) = lost_without_copy(RepairConfig::default());
    p.crash();
    p.both(|m| m.disk.drill = true);
    p.advance(2 * DAY);
    p.restart();
    assert!(awaits_resend(p.state()), "a read-only start closes nothing");
    p.store.tick().unwrap();
    assert!(awaits_resend(p.state()));
    let id = p.id_of(Corruption::File(f, None));
    for refused in [
        block_on(p.store.repair_done(pos(at[0]))),
        block_on(p.store.acknowledge_losses(&[pos(at[0])])),
        block_on(p.store.acknowledge_corruptions(&[id])),
    ] {
        assert!(matches!(refused, Err(WriteError::ReadOnly(_))));
    }
    p.compare();
}

#[test]
fn a_failed_sync_alerts_its_fault_while_the_store_is_open() {
    let mut p = Pair::new(RepairConfig::default());
    let s = p.series;
    p.both(|m| {
        m.emit(ModelReading::num(s, m.wall, 1.0)).unwrap();
        m.commit(Some(Fault::SyncError(WriteOutcome::Survived)))
            .is_err()
    });
    let attention = p.store.attention();
    assert!(
        matches!(
            attention[..],
            [Alert::Fault(crate::Fault::SyncFailed { .. })]
        ),
        "{attention:?}"
    );
    block_on(p.store.shutdown()).unwrap();
    assert_eq!(p.store.attention(), []);
}

#[test]
fn a_finding_is_named_by_its_file_s_kind() {
    let mut p = Pair::new(RepairConfig::default());
    p.segment();
    let outputs = p.both(|m| m.compact(None::<CompactionCrash>).unwrap());
    let f = *outputs
        .iter()
        .find(|f| p.twin.disk.files[f].class == FileClass::Current)
        .unwrap();
    p.damage(f);
    let CorruptionId::File {
        kind: 2,
        file_id,
        epoch,
    } = p.alerting()[0].id
    else {
        panic!("{:?}", p.alerting());
    };
    let named = |kind| CorruptionId::File {
        kind,
        file_id,
        epoch,
    };
    let record = CorruptionId::ManifestRecord {
        epoch: epoch.unwrap(),
    };
    block_on(p.store.acknowledge_corruptions(&[named(1), record])).unwrap();
    assert_eq!(p.alerting().len(), 1, "no such corruption");
    p.compare();
    let id = Corruption::File(f, epoch);
    p.acknowledge_corruptions(&[id]);
    assert!(p.alerting().is_empty());
}

#[test]
fn an_unreachable_bucket_with_files_to_upload_raises_nothing() {
    let mut p = Pair::new(RepairConfig::default());
    p.both(|m| m.disk.bucket.reachable = false);
    p.segment();
    assert_eq!(p.twin.attention(), [ModelAlert::BackupStalled]);
    assert!(p.healthy() && p.store.attention().is_empty());
}

/// The model never drops a file, so this one is taken out by hand.
#[test]
fn an_alert_of_a_file_the_model_no_longer_holds_can_be_acknowledged() {
    let mut p = Pair::new(RepairConfig::default());
    let (f, _) = p.segment();
    p.upload();
    p.damage(f);
    p.store
        .with_model(|m| m.disk.files.remove(&f).map(|_| ()))
        .unwrap()
        .unwrap();
    let [Alert::Corruption(c)] = &p.store.attention()[..] else {
        panic!("{:?}", p.store.attention());
    };
    block_on(p.store.acknowledge_corruptions(std::slice::from_ref(&c.id))).unwrap();
    assert_eq!(p.store.attention(), []);
}
