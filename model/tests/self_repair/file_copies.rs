//! Losses of files restored from their copies (§8 Self-repair stage 1; Q-12876, Q-12879, Q-10377).

use kvik_model::engine::{
    Alert, Corruption, FileId, ManifestOp, ManifestRecord, Model, Reason, RecordLost, RepairConfig,
};
use kvik_model::recovery::{LossState, Outcome};
use kvik_model::types::{DAY, HOUR, MINUTE, Position, SECOND, SeriesId};

use super::{finding, held, only_loss, sealed_facts, store};

/// Damages the hot copies of `files` while the bucket cannot be reached and records each lost.
fn lose(m: &mut Model, files: &[FileId]) {
    m.disk.bucket.reachable = false;
    for f in files {
        m.corrupt_hot(*f);
    }
    m.scrub();
    for f in files {
        record(m, *f);
    }
}

fn record(m: &mut Model, file: FileId) {
    m.record_file_lost(RecordLost {
        file,
        abandon_sources: false,
    })
    .unwrap();
}

/// An uploaded segment recorded lost with the bucket away, and back since.
fn lost_with_copy(repair: RepairConfig) -> (Model, SeriesId, FileId, Vec<Position>) {
    let (mut m, s) = store(repair);
    let (f, p) = sealed_facts(&mut m, s);
    m.upload();
    lose(&mut m, &[f]);
    m.disk.bucket.reachable = true;
    (m, s, f, p)
}

/// Two uploaded segments, adjacent in the log, recorded lost under one identity.
fn two_lost() -> (Model, [FileId; 2], Vec<Position>) {
    let (mut m, s) = store(RepairConfig::default());
    let (f, mut p) = sealed_facts(&mut m, s);
    let (g, q) = sealed_facts(&mut m, s);
    p.extend(q);
    m.upload();
    lose(&mut m, &[f, g]);
    one_identity(&mut m);
    m.disk.bucket.reachable = true;
    (m, [f, g], p)
}

/// Makes every recorded loss one, as those of the outputs of one run, whose ranges meet, are.
fn one_identity(m: &mut Model) {
    let identity = m.disk.lost_records()[0].identity;
    for r in &mut m.disk.manifest {
        match &mut r.op {
            ManifestOp::LostRange { identity: i, .. }
            | ManifestOp::FileLost { identity: i, .. } => *i = identity,
            _ => {}
        }
    }
}

fn state(m: &Model) -> Option<LossState> {
    only_loss(m).state
}

#[test]
fn a_file_scoped_loss_is_closed_as_restored_in_full_when_its_copy_is_swapped_in() {
    let (mut m, _, f, p) = lost_with_copy(RepairConfig::default());
    assert_eq!(state(&m), Some(LossState::Copying));
    assert!(!held(&m, &p));
    assert!(m.restore_file(f));
    assert_eq!(state(&m), Some(LossState::Closed(Outcome::Restored(3))));
    assert!(only_loss(&m).acknowledged && m.disk.lost_files().is_empty());
    assert!(held(&m, &p), "the positions hold the same facts again");
    let alert = vec![Alert::Corruption(finding(&m, f))];
    assert_eq!(m.attention(), alert, "the corruption still alerts (Q-240)");
    assert!(!m.health().reasons.contains(&Reason::Quarantined(f)));
    let back = m
        .disk
        .manifest
        .iter()
        .position(|r| r.op == ManifestOp::FileBack { file: f });
    let closed = m.disk.manifest.iter().position(
        |r| matches!(&r.op, ManifestOp::Acknowledge { losses, .. } if !losses.is_empty()),
    );
    assert!(back.is_some() && back < closed, "listed, then closed");
    m.restart();
    assert_eq!(state(&m), Some(LossState::Closed(Outcome::Restored(3))));
    assert!(held(&m, &p));
    assert_eq!(m.attention(), alert);
}

/// Q-12876, on a file its loss retired, as the store retires every one.
#[test]
fn a_retired_lost_file_is_listed_again_from_the_record_that_lists_it_on() {
    let (mut m, _, f, p) = lost_with_copy(RepairConfig::default());
    let retired = m.disk.latest_epoch() + 1;
    m.disk.manifest.push(ManifestRecord {
        epoch: retired,
        at: m.wall,
        op: ManifestOp::Publish {
            added: Vec::new(),
            retired: vec![f],
            moved: Vec::new(),
        },
    });
    assert!(m.disk.retired().contains_key(&f));
    assert!(m.restore_file(f));
    assert!(!m.disk.retired().contains_key(&f));
    assert!(!m.disk.listed_at(retired).contains(&f));
    assert!(m.disk.listed_at(retired + 1).contains(&f));
    assert!(held(&m, &p));
}

#[test]
fn a_loss_of_two_files_stays_open_until_both_are_back() {
    let (mut m, [f, g], p) = two_lost();
    for (first, second) in [(f, g), (g, f)] {
        let mut c = m.clone();
        assert!(c.restore_file(first));
        assert_eq!(state(&c), Some(LossState::Copying));
        assert_eq!(c.disk.lost_files().len(), 1);
        assert!(c.restore_file(second));
        let n = p.len() as u64;
        assert_eq!(n, 6);
        assert_eq!(state(&c), Some(LossState::Closed(Outcome::Restored(n))));
        assert!(held(&c, &p));
    }
    // One whose other copy never answers ends by the wait, and stays so.
    assert!(m.restore_file(f));
    m.lose_object(g);
    m.disk.judged_lost.insert(g);
    m.advance(24 * HOUR);
    assert_eq!(m.repair(), Ok(1));
    assert_eq!(state(&m), Some(LossState::Closed(Outcome::ResendEnded)));
}

/// Q-13684: the loss is not restored while a file of it that was back is damaged again.
#[test]
fn a_loss_of_two_files_stays_open_while_the_first_one_back_is_damaged_again() {
    let (m, [f, g], p) = two_lost();
    for (first, second) in [(f, g), (g, f)] {
        let mut m = m.clone();
        assert!(m.restore_file(first));
        m.corrupt_hot(first);
        assert_eq!(m.scrub(), [first]);
        assert!(m.restore_file(second));
        assert!(m.disk.lost_files().is_empty());
        assert!(!only_loss(&m).acknowledged);
        m.restart();
        assert!(!only_loss(&m).acknowledged);
        assert!(m.restore_file(first));
        assert_eq!(state(&m), Some(LossState::Closed(Outcome::Restored(6))));
        assert!(held(&m, &p));
    }
}

/// A later record of the loss voids its earlier closing (`format.md` A.14), so the next one counts every file.
#[test]
fn a_second_file_lost_after_the_first_is_back_closes_the_loss_with_both_counts() {
    let (mut m, s) = store(RepairConfig::default());
    let (f, mut p) = sealed_facts(&mut m, s);
    let (g, q) = sealed_facts(&mut m, s);
    p.extend(q);
    m.upload();
    for (file, n) in [(f, 3), (g, 6)] {
        lose(&mut m, &[file]);
        one_identity(&mut m);
        m.disk.bucket.reachable = true;
        assert_eq!(state(&m), Some(LossState::Copying));
        assert!(m.restore_file(file));
        assert_eq!(state(&m), Some(LossState::Closed(Outcome::Restored(n))));
    }
    assert!(held(&m, &p));
}

#[test]
fn a_file_scoped_loss_with_a_log_scoped_part_is_not_closed_by_its_files() {
    let (mut m, _, f, p) = lost_with_copy(RepairConfig::default());
    let identity = only_loss(&m).identity;
    let mut log = m
        .disk
        .manifest
        .iter()
        .find(|r| matches!(r.op, ManifestOp::LostRange { .. }))
        .cloned()
        .unwrap();
    log.epoch = m.disk.latest_epoch() + 1;
    m.disk.manifest.push(log);
    assert!(m.disk.log_losses().contains_key(&identity));
    assert!(m.restore_file(f));
    assert!(
        matches!(state(&m), Some(LossState::AwaitingResend { .. })),
        "Q-12879"
    );
    assert!(!held(&m, &p));
}

#[test]
fn a_file_scoped_loss_closed_by_an_operator_or_the_wait_is_not_restored() {
    for by_operator in [true, false] {
        let (mut m, _, f, p) = lost_with_copy(RepairConfig::default());
        m.disk.judged_lost.insert(f);
        m.lose_object(f);
        let want = if by_operator {
            m.acknowledge_losses(&[only_loss(&m).identity]).unwrap();
            Outcome::Operator
        } else {
            m.advance(24 * HOUR);
            assert_eq!(m.repair(), Ok(1));
            Outcome::ResendEnded
        };
        let l = only_loss(&m);
        assert_eq!(l.state, Some(LossState::Closed(want)));
        assert!(l.acknowledged);
        m.find_object(f);
        let records = m.disk.manifest.len();
        assert!(!m.restore_file(f), "Q-246");
        m.check_bucket().unwrap();
        assert_eq!(m.disk.manifest.len(), records);
        assert_eq!(state(&m), Some(LossState::Closed(want)));
        assert!(!held(&m, &p));
    }
}

/// A file recorded lost whose copy is gone, its loss closed by the wait.
fn closed_by_the_wait() -> (Model, FileId) {
    let (mut m, _, f, _) = lost_with_copy(RepairConfig::default());
    m.disk.judged_lost.insert(f);
    m.lose_object(f);
    m.advance(24 * HOUR);
    assert_eq!(m.repair(), Ok(1));
    (m, f)
}

/// Q-10425: closed, it no longer degrades health, and its finding still asks for a person.
#[test]
fn a_loss_the_engine_closed_is_acknowledged_with_its_finding_unseen() {
    let (mut m, f) = closed_by_the_wait();
    let closed = Some(LossState::Closed(Outcome::ResendEnded));
    let l = only_loss(&m);
    assert!(l.acknowledged && l.state == closed);
    let degrades = |m: &Model| {
        let mut reasons = m.health().reasons.into_iter();
        reasons.any(|r| matches!(r, Reason::DataLost(..)))
    };
    assert!(!degrades(&m));
    let found = finding(&m, f);
    assert_eq!(m.attention(), [Alert::Corruption(found)]);
    // Naming it is no operator's close: only its finding is named seen.
    m.acknowledge_losses(&[l.identity]).unwrap();
    let last = &m.disk.manifest.last().unwrap().op;
    assert!(
        matches!(last, ManifestOp::Acknowledge { losses, seen } if losses.is_empty() && *seen == [found])
    );
    assert_eq!(state(&m), closed);
    assert!(m.attention().is_empty());
}

/// The store's last file lost again, over the range its loss closed.
fn lost_after(m: &mut Model) {
    let mut records = m.disk.manifest.iter().rev();
    let mut again = records
        .find(|r| matches!(r.op, ManifestOp::FileLost { .. }))
        .cloned()
        .unwrap();
    again.epoch = m.disk.latest_epoch() + 1;
    m.disk.manifest.push(again);
}

/// Q-7030: the range is covered, the later file's part is not closed.
#[test]
fn a_file_lost_after_the_engine_closed_the_loss_leaves_it_open_until_its_finding_is_seen() {
    let (mut m, f) = closed_by_the_wait();
    lost_after(&mut m);
    let l = only_loss(&m);
    assert!(!l.acknowledged, "{l:?}");
    assert!(matches!(l.state, Some(LossState::AwaitingResend { .. })));
    let found = finding(&m, f);
    m.acknowledge_corruptions(&[found]).unwrap();
    assert!(only_loss(&m).acknowledged);
    assert_eq!(state(&m), Some(LossState::Closed(Outcome::ResendEnded)));
}

/// Q-248: naming the finding would close the file's part, its range closed before.
#[test]
fn an_operator_does_not_close_a_loss_opened_again_while_its_copy_is_coming() {
    let (mut m, f) = closed_by_the_wait();
    lost_after(&mut m);
    m.find_object(f);
    m.disk.judged_lost.remove(&f);
    assert_eq!(state(&m), Some(LossState::Copying));
    let records = m.disk.manifest.len();
    m.acknowledge_losses(&[only_loss(&m).identity]).unwrap();
    assert_eq!(state(&m), Some(LossState::Copying));
    assert_eq!(m.disk.manifest.len(), records);
}

/// Q-13134: the swap of one file writes no closing record, so the loss stays open for the other, closed before or not.
#[test]
fn a_loss_opened_again_after_an_operator_closed_it_stays_open_once_the_file_lost_again_is_back() {
    let (mut m, [f, _], _) = two_lost();
    assert!(m.restore_file(f));
    m.disk.bucket.reachable = false;
    let id = only_loss(&m).identity;
    let objects = std::mem::take(&mut m.disk.bucket.objects);
    m.acknowledge_losses(&[id]).unwrap();
    assert_eq!(state(&m), Some(LossState::Closed(Outcome::Operator)));
    m.disk.bucket.objects = objects;
    lose(&mut m, &[f]);
    one_identity(&mut m);
    m.disk.bucket.reachable = true;
    assert_eq!(state(&m), Some(LossState::Copying));
    assert!(m.restore_file(f));
    for _ in 0..2 {
        assert_eq!(state(&m), Some(LossState::Copying));
        m.restart();
    }
}

/// Q-13717: naming a loss whose copy is coming sees no finding of it, also not that of a file already back.
#[test]
fn naming_a_loss_whose_copy_is_coming_sees_no_finding_of_a_file_already_back() {
    let (m, [f, g], _) = two_lost();
    for (first, again) in [(f, false), (g, false), (f, true)] {
        let mut m = m.clone();
        assert!(m.restore_file(first));
        if again {
            m.corrupt_hot(first);
            assert_eq!(m.scrub(), [first]);
            assert!(m.restore_file(g));
        }
        assert_eq!(state(&m), Some(LossState::Copying));
        let (records, asks) = (m.disk.manifest.len(), m.attention());
        m.acknowledge_losses(&[only_loss(&m).identity]).unwrap();
        assert_eq!(m.disk.manifest.len(), records);
        assert_eq!(m.attention(), asks);
    }
}

/// An operator's record that names no finding seen, as none the store writes, closes no file's part (Q-10425).
#[test]
fn an_operator_s_record_by_range_alone_leaves_a_file_s_loss_open() {
    let (mut m, ..) = lost_with_copy(RepairConfig::default());
    m.disk.bucket.reachable = false;
    m.acknowledge_losses(&[only_loss(&m).identity]).unwrap();
    for r in &mut m.disk.manifest {
        if let ManifestOp::Acknowledge { seen, .. } = &mut r.op {
            seen.clear();
        }
    }
    let l = only_loss(&m);
    assert!(!l.acknowledged && !matches!(l.state, Some(LossState::Closed(_))));
}

/// Q-13714.
#[test]
fn repair_done_s_note_ends_with_the_operator_s_close() {
    let manual = RepairConfig {
        manual: true,
        ..RepairConfig::default()
    };
    let (mut m, _, f, _) = lost_with_copy(manual);
    m.disk.judged_lost.insert(f);
    m.lose_object(f);
    let l = only_loss(&m);
    m.repair_done(l.identity).unwrap();
    assert_eq!(state(&m), Some(LossState::AwaitingOperator));
    m.acknowledge_losses(&[l.identity]).unwrap();
    assert_eq!(state(&m), Some(LossState::Closed(Outcome::Operator)));
    let mut records = m.disk.manifest.iter();
    let mut grown = records
        .find(|r| matches!(r.op, ManifestOp::LostRange { .. }))
        .cloned()
        .unwrap();
    grown.epoch = m.disk.latest_epoch() + 1;
    grown.at = m.wall;
    if let ManifestOp::LostRange { to, .. } = &mut grown.op {
        *to = to.next();
    }
    m.disk.manifest.push(grown);
    let until = m.wall + DAY;
    assert_eq!(state(&m), Some(LossState::AwaitingResend { until }));
}

#[test]
fn an_object_that_answers_again_without_a_swap_closes_no_file_scoped_loss() {
    let (mut m, _, f, p) = lost_with_copy(RepairConfig::default());
    m.lose_object(f);
    m.disk.judged_lost.insert(f);
    assert!(matches!(state(&m), Some(LossState::AwaitingResend { .. })));
    m.find_object(f);
    m.check_bucket().unwrap();
    assert_eq!(state(&m), Some(LossState::Copying));
    assert!(!held(&m, &p));
    assert!(m.restore_file(f));
    assert_eq!(state(&m), Some(LossState::Closed(Outcome::Restored(3))));
}

#[test]
fn a_file_restored_and_lost_again_opens_the_same_identity() {
    let (mut m, _, f, p) = lost_with_copy(RepairConfig::default());
    let identity = only_loss(&m).identity;
    assert!(m.restore_file(f));
    let first = finding(&m, f);
    m.acknowledge_corruptions(&[first]).unwrap();
    m.advance(DAY);
    lose(&mut m, &[f]);
    let l = only_loss(&m);
    assert_eq!(l.identity, identity);
    assert_eq!(l.state, Some(LossState::Copying));
    assert!(!l.acknowledged && !held(&m, &p));
    let second = finding(&m, f);
    assert!(second != first && matches!(second, Corruption::File(..)));
    m.disk.bucket.reachable = true;
    m.advance(SECOND);
    assert!(m.restore_file(f));
    assert_eq!(state(&m), Some(LossState::Closed(Outcome::Restored(3))));
    assert!(held(&m, &p));
}

/// Q-10377: the wait runs from the record that ended the hope of a copy, so the loss is offered before it closes.
#[test]
fn until_counts_from_the_record_that_judged_the_copy_lost() {
    let (mut m, _, f, _) = lost_with_copy(RepairConfig::default());
    // Its damaged local file gone too, the loss waits on the object alone.
    m.disk.quarantined.remove(&f);
    m.disk.hot.remove(&f);
    let recorded = m.wall;
    m.lose_object(f);
    m.advance(3 * DAY);
    assert_eq!(state(&m), Some(LossState::AwaitingOperator), "guarded");
    let mut judged = Vec::new();
    for _ in 0..3 {
        m.advance(5 * MINUTE);
        judged = m.check_bucket().unwrap();
    }
    assert_eq!(judged, vec![f]);
    let until = m.wall + 24 * HOUR;
    assert!(until > recorded + 4 * DAY);
    assert_eq!(state(&m), Some(LossState::AwaitingResend { until }));
    assert_eq!(m.repair(), Ok(0), "offered before it closes");
    assert_eq!(m.resend_requests().len(), 1);
    m.restart();
    assert_eq!(state(&m), Some(LossState::AwaitingResend { until }));
    m.advance(24 * HOUR);
    assert_eq!(m.repair(), Ok(1));
    assert_eq!(state(&m), Some(LossState::Closed(Outcome::ResendEnded)));
}
