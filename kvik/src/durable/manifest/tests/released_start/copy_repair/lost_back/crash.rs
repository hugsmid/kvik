//! Crashes of the swap of a recorded lost file, and what the next start makes of what they leave (Q-249, Q-12876;
//! `docs/format.md` A.18).

use sha2::{Digest, Sha256};

use super::super::start::link_and_replace;
use super::*;

/// How far a swap got, by what is durable after the crash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Reached {
    Nothing,
    Linked,
    Renamed,
    Listed,
    Cleared,
    Closed,
}

fn sha(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

fn reached(r: &Rig, f: &FileDescription, epoch: u64) -> Reached {
    let c = records(r);
    let file = f.file_ref();
    if !restored_closings(&c).is_empty() {
        Reached::Closed
    } else if c.cleared(&Corruption::File { file, epoch }) {
        Reached::Cleared
    } else if !c.is_lost_file(file) {
        Reached::Listed
    } else if r.fs.read(&n_path(r, f)).map(|b| sha(&b)) == Some(f.hash) {
        Reached::Renamed
    } else if r.fs.read(&kept(r, f, epoch)).is_some() {
        Reached::Linked
    } else {
        Reached::Nothing
    }
}

/// A [`lost`] store with its writer shut down, and the finding its loss came from.
fn lost_and_closed(name: &str) -> (Lost, u64) {
    let l = lost(name);
    let epoch = quarantine_epoch(&l.w, &l.f).unwrap();
    l.w.shutdown().unwrap();
    (l, epoch)
}

/// Schedules in a row whose steps met no crash, which end one round over the crash points.
const SPENT: usize = 8;

/// A crash at every file operation of the steps, then a power loss, whole or partial by turns. The writer's threads
/// move the crash points by timing, so rounds over them go on until each state between two records was met.
#[test]
fn a_crash_at_any_file_operation_of_the_swap_of_a_lost_file_rolls_forward() {
    let (l, epoch) = lost_and_closed("back-crash");
    let damaged = sha(&l.n());
    let n = l.positions();
    let restored = Some(LossState::Closed(Closed::Restored { positions: n }));
    let clean = l.r.fs.snapshot();
    let whole = {
        let run = on(&l.r, clean.snapshot());
        let partial = facts(&open_reader(&run)).unwrap();
        run.fs.poke(&n_path(&run, &l.f), 0, &l.plain);
        let mut a = appender(&run);
        for b in back_records(&l.f, epoch) {
            a.append(b, 20).unwrap();
        }
        drop(a);
        let whole = facts(&open_reader(&run)).unwrap();
        assert!(partial.len() < whole.len());
        whole
    };
    let mut met = std::collections::BTreeMap::new();
    let (mut at, mut quiet, mut round) = (0, 0, 0u64);
    loop {
        if quiet == SPENT {
            round += 1;
            if round >= 2 && met.len() == 6 {
                break;
            }
            assert!(round < 32, "not every state was met: {met:?}");
            (at, quiet) = (0, 0);
        }
        let run = on(&l.r, clean.snapshot());
        let source = Fake::new(l.plain.clone());
        let w = open_with(&run, &source);
        run.fs.crash_after(at);
        for _ in 0..3 {
            let _ = step(&w);
        }
        quiet = if run.fs.crashed() { 0 } else { quiet + 1 };
        drop(w);
        if (at as u64 + round).is_multiple_of(2) {
            run.fs.power_loss();
        } else {
            run.fs.power_loss_partial(at as u64 + (round << 16));
        }
        let now = run.fs.read(&n_path(&run, &l.f)).map(|b| sha(&b));
        assert!(
            now == Some(damaged) || now == Some(l.f.hash),
            "{at}: N is {now:?}"
        );
        let got = reached(&run, &l.f, epoch);
        *met.entry(got).or_insert(0) += 1;

        let w = Writer::open(&run.config).unwrap_or_else(|e| panic!("{at}: {e}"));
        w.drive_repair();
        let c = records(&run);
        let file = l.f.file_ref();
        if got >= Reached::Renamed {
            assert_eq!(state_of(&w.losses(), &l.f), restored, "{at}: {got:?}");
            assert_eq!(cleared_by(&w, &l.f, epoch), Some(5), "{at}: {got:?}");
            assert_eq!(restored_closings(&c), [(Some(n), false)], "{at}: {got:?}");
            assert!(c.file(file).unwrap().is_live(), "{at}: {got:?}");
            assert_eq!(facts(&open_reader(&run)).unwrap(), whole, "{at}: {got:?}");
        } else {
            assert_eq!(c.closings().count(), 0, "{at}: {got:?}");
            assert_eq!(c.restorable(file), Some(epoch), "{at}: {got:?}");
            assert_eq!(cleared_by(&w, &l.f, epoch), None, "{at}: {got:?}");
        }
        w.set_copy_source(source.clone(), COPY_WAIT);
        let s = swap(&w);
        assert_eq!(
            matches!(s, CopyStep::Swapped { .. }),
            got < Reached::Renamed,
            "{at}: {got:?}, {s:?}"
        );
        assert_eq!(state_of(&w.losses(), &l.f), restored, "{at}: {got:?}");
        assert_eq!(restored_closings(&records(&run)), [(Some(n), false)]);
        assert_eq!(run.fs.read(&n_path(&run, &l.f)), Some(l.plain.clone()));
        assert_eq!(facts(&open_reader(&run)).unwrap(), whole, "{at}: {got:?}");
        w.shutdown().unwrap();
        assert_eq!(facts(&open_reader(&run)).unwrap(), whole, "{at}: {got:?}");
        at += 1;
    }
}

/// Cuts the manifest inside its last record.
fn tear(r: &Rig) {
    let path = r.dir.join(MANIFEST);
    let len = r.fs.read(&path).unwrap().len() - 5;
    let f = r.fs.open(&path, OpenMode::ReadWrite).unwrap();
    f.set_len(len as u64).unwrap();
    f.sync_all().unwrap();
}

/// A store whose file is back and whose closing record is torn.
fn torn_closing(name: &str) -> (Lost, u64) {
    let l = lost(name);
    let epoch = quarantine_epoch(&l.w, &l.f).unwrap();
    l.source.set(Answer::Copy);
    assert!(matches!(swap(&l.w), CopyStep::Swapped { .. }));
    assert_eq!(l.state(), l.restored());
    l.w.shutdown().unwrap();
    tear(&l.r);
    assert_eq!(reached(&l.r, &l.f, epoch), Reached::Cleared);
    (l, epoch)
}

#[test]
fn a_torn_restored_closing_is_given_again_with_the_same_count() {
    let (l, _) = torn_closing("back-torn");
    let w = Writer::open(&l.r.config).unwrap();
    assert_eq!(state_of(&w.losses(), &l.f), l.restored());
    assert_eq!(
        restored_closings(&l.catalogue()),
        [(Some(l.positions()), false)]
    );
    w.shutdown().unwrap();
}

#[test]
fn a_torn_restored_closing_is_not_given_again_over_a_later_loss() {
    let (l, first) = torn_closing("back-torn-lost");
    let mut a = appender(&l.r);
    let [q, lost] = super::super::super::lost_file::w1_w2(a.catalogue(), &l.f);
    let epoch = a.append(q, 30).unwrap();
    a.append(lost, 30).unwrap();
    drop(a);
    damage(&l.r, &l.f);
    let source = Fake::new(l.plain.clone());
    let w = open_with(&l.r, &source);
    assert!(matches!(
        state_of(&w.losses(), &l.f),
        Some(LossState::AwaitingResend { .. })
    ));
    let c = l.catalogue();
    assert_eq!(c.closings().count(), 0);
    assert!(epoch > first && c.restorable(l.f.file_ref()) == Some(epoch));
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    assert_eq!(state_of(&w.losses(), &l.f), l.restored());
    w.shutdown().unwrap();
}

/// Read back clean under the identity it had: outcome 4 would name the finding seen and so close the loss, with its
/// rows still left out.
#[test]
fn a_lost_file_that_reads_clean_beside_its_link_keeps_its_loss_open() {
    let (l, epoch) = lost_and_closed("back-same-identity");
    link_and_replace(&l.r, &l.f, epoch, None);
    l.r.fs.poke(&n_path(&l.r, &l.f), 0, &l.plain);
    let len = manifest_len(&l.r);
    let source = Fake::new(l.plain.clone());
    let w = open_with(&l.r, &source);
    assert_eq!(manifest_len(&l.r), len, "the start writes nothing");
    assert_eq!(cleared_by(&w, &l.f, epoch), None);
    assert!(matches!(
        state_of(&w.losses(), &l.f),
        Some(LossState::AwaitingResend { .. })
    ));
    assert!(l.r.fs.read(&kept(&l.r, &l.f, epoch)).is_some());
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    assert_eq!(state_of(&w.losses(), &l.f), l.restored());
    w.shutdown().unwrap();
}

/// Q-246: the swap stopped after its rename, and the loss was closed before the next start.
#[test]
fn a_start_after_the_rename_lists_no_file_whose_loss_was_closed() {
    let l = lost("back-closed-start");
    let epoch = quarantine_epoch(&l.w, &l.f).unwrap();
    l.w.acknowledge_losses(&[l.identity()]).unwrap();
    l.w.shutdown().unwrap();
    link_and_replace(&l.r, &l.f, epoch, Some(&l.plain));
    let len = manifest_len(&l.r);
    let w = open_with(&l.r, &l.source);
    l.source.set(Answer::Copy);
    assert_eq!(step(&w), CopyStep::Idle);
    assert_eq!(manifest_len(&l.r), len);
    let closed = Some(LossState::Closed(Closed::Operator));
    assert_eq!(state_of(&w.losses(), &l.f), closed);
    assert!(l.catalogue().is_lost_file(l.f.file_ref()));
    w.shutdown().unwrap();
}
