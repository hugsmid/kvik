//! What a rebuild does with the file it kept, which finding it ends, and what it asks for once its record is synced.

use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{Body, OUTCOME_REBUILT_IN_PLACE};
use kvik_log::writer::share::Background;

use super::tests::{
    Row, fail_the_record, kept_path, planned, report, settle, state, store, taken, turn, turns,
};
use super::*;
use crate::durable::repair::copy::CopyAnswer;
use crate::durable::repair::segment::Examine;
use crate::durable::repair::segment::loss_tests::{FILE, Judged, Store};

/// A copy of `d` recorded in the bucket.
pub(super) fn copy_record(d: &FileDescription) -> Body {
    use kvik_files::catalogue::Tier;
    use kvik_files::tier::{CopyVerified, DeepCopy};
    CopyVerified {
        file: d.clone(),
        tier: Tier::Deep,
        copy: DeepCopy {
            size: 9,
            sha256: [2; 32],
            restatement: 0,
        },
    }
    .to_body()
}

/// Q-10919.
#[test]
fn a_renamed_file_damaged_before_its_record_is_rebuilt_from_the_file_it_replaced() {
    for row in [Row::Seal, Row::Batch, Row::SealedBad] {
        let twin = store(row, "kept-twin");
        let old = twin.r.bytes();
        turns(&twin);
        let want = state(&twin);
        // In the next run, and in the one whose record failed only at the directory's sync.
        for restart in [true, false] {
            let s = store(row, &format!("kept-{restart}"));
            let mut e = turn(&s);
            if restart {
                fail_the_record(&s, &mut e);
            } else {
                use kvik_log::fs::FaultOp;
                s.r.fs
                    .fail_nth(FaultOp::SyncDir, "log", 1, std::io::ErrorKind::Other);
                while s.r.bytes() == old {
                    e.step();
                }
            }
            assert_eq!(s.r.bytes(), planned(&old), "{row:?}");
            s.damage(0);
            let s = if restart {
                drop(e);
                s.r.fs.restart();
                let s = s.reopen();
                turns(&s);
                s
            } else {
                settle(&s, &mut e);
                s
            };
            assert_eq!(state(&s), want, "{row:?}, restart {restart}");
            assert!(taken(&s));
        }
    }
}

/// Q-10919: the kept file is the source only where it holds more batches, so this one is examined as any other.
#[test]
fn a_renamed_file_whose_seal_alone_is_damaged_since_is_its_own_source() {
    let s = store(Row::SealedBad, "kept-equal");
    let old = s.r.bytes();
    let mut e = turn(&s);
    fail_the_record(&s, &mut e);
    drop(e);
    s.r.fs.restart();
    let s = s.reopen();
    assert_eq!(s.r.bytes(), planned(&old));
    s.r.damage_seal();
    turns(&s);
    assert_eq!(s.quarantines(), 1);
    let got = state(&s);
    assert_eq!((got.restated, got.losses.len()), (1, 1));
    assert_eq!(got.bytes, planned(&old));
    assert!(taken(&s));
}

/// Steps until idle, up to a limit.
fn steps(e: &mut Examine) -> usize {
    let mut n = 0;
    while e.next() != Next::Idle && n < 100 {
        e.step();
        n += 1;
    }
    n
}

#[test]
fn a_record_that_is_due_hands_the_checks_entry_over() {
    // The manifest cannot be written.
    let s = store(Row::Batch, "entry-faulted");
    let mut e = turn(&s);
    fail_the_record(&s, &mut e);
    s.held_by_check();
    let before = s.r.drops();
    let n = steps(&mut e);
    assert!(n < 10, "{n} steps");
    assert_eq!(s.r.drops() - before, 1);
    assert_eq!(state(&s).restated, 0);
    drop(e);
    s.r.fs.restart();

    // A copy may come: the attached backup has judged none.
    let s = s.reopen();
    s.append(copy_record(&state(&s).description));
    s.held_by_check();
    let mut e = turn(&s);
    e.over(Box::new(s.segments(true)));
    let before = s.r.drops();
    let n = steps(&mut e);
    assert!(n < 10, "{n} steps");
    assert_eq!(s.r.drops() - before, 1);
    assert_eq!(state(&s).restated, 0);

    // Nothing in the way: the one read is enough, and the entry was no transient one.
    let s = store(Row::Batch, "entry-due");
    let mut e = turn(&s);
    fail_the_record(&s, &mut e);
    drop(e);
    s.r.fs.restart();
    let s = s.reopen();
    s.held_by_check();
    let before = s.r.drops();
    steps(&mut turn(&s));
    assert_eq!(state(&s).restated, 1);
    assert_eq!((s.r.drops() - before, s.r.transient()), (1, 0));
}

#[test]
fn a_kept_file_damaged_too_is_no_source_and_the_further_loss_is_recorded() {
    let s = store(Row::Batch, "kept-damaged");
    let mut e = turn(&s);
    fail_the_record(&s, &mut e);
    drop(e);
    s.r.fs.restart();
    let s = s.reopen();
    let epoch = state(&s).finding.unwrap();
    s.damage(0);
    s.r.fs
        .poke(&kept_path(&s, epoch), s.r.offsets[0] as usize, &[0; 8]);
    settle(&s, &mut turn(&s));
    settle(&s, &mut turn(&s));
    let got = state(&s);
    assert_eq!(got.restated, 1);
    assert_eq!(got.description.range, Some(((1, 9), (1, 12))));
    assert!(taken(&s));
}

/// The examination of `s` with a backup attached that holds no copy.
fn without_a_copy(s: &Store) -> Examine {
    let mut e = s.rebuilding(true, HashMap::new(), Some(report(s)));
    e.over(Box::new(Judged {
        slot: s.segments(true),
        answer: Arc::new(Mutex::new(CopyAnswer::NoCopy)),
    }));
    e
}

fn found(s: &Store, reason: Reason) -> u64 {
    let q = Quarantine {
        file: state(s).description,
        reason,
        copy_tried: CopyTried::Deep,
    };
    s.append(q.to_body());
    s.catalogue().last_epoch()
}

/// The findings the rebuild's record names.
fn cleared(s: &Store) -> Vec<u64> {
    use kvik_files::corruption::Corruption;
    let image = s.image();
    let a = image
        .records
        .iter()
        .find_map(|p| match &p.record.body {
            Body::Acknowledgement(a) if a.outcome == Some(OUTCOME_REBUILT_IN_PLACE) => Some(a),
            _ => None,
        })
        .unwrap();
    let of = |c: &Corruption| match c {
        Corruption::File { epoch, .. } => *epoch,
        _ => panic!("{c:?}"),
    };
    a.seen.iter().map(of).collect()
}

#[test]
fn a_rebuild_names_the_finding_about_the_local_file_whatever_the_order_of_those_about_its_copy() {
    for reason in [Reason::LostInBucket, Reason::DamagedInDeep] {
        for copy_first in [true, false] {
            let s = store(Row::Batch, &format!("finding-{reason:?}-{copy_first}"));
            s.append(copy_record(&state(&s).description));
            let (bucket, hot) = if copy_first {
                let b = found(&s, reason);
                (b, found(&s, Reason::DamagedOnHot))
            } else {
                let h = found(&s, Reason::DamagedOnHot);
                (found(&s, reason), h)
            };
            settle(&s, &mut without_a_copy(&s));
            assert_eq!(cleared(&s), [hot], "{reason:?}, {copy_first}");
            let c = s.catalogue();
            assert_eq!(c.hot_finding(FILE), None);
            assert_eq!(c.bucket_finding(FILE), Some((bucket, reason)));
            assert!(s.r.fs.read(&kept_path(&s, hot)).is_some());
        }
    }
}

/// The segment is the one described, so nothing is known against the local file, and any copy holds the same bytes.
#[test]
fn a_segment_sealed_over_damage_is_rebuilt_with_a_copy_recorded_whether_or_not_a_backup_is_attached()
 {
    for attached in [true, false] {
        for judged in [true, false] {
            let s = store(Row::SealedBad, &format!("copied-{attached}-{judged}"));
            s.append(copy_record(&state(&s).description));
            if judged {
                found(&s, Reason::LostInBucket);
            }
            let mut e = s.rebuilding(attached, HashMap::new(), Some(report(&s)));
            settle(&s, &mut e);
            assert_eq!(state(&s).restated, 1, "{attached}, {judged}");
            assert_eq!(cleared(&s), [0; 0], "{attached}, {judged}");
            let c = s.catalogue();
            assert!(c.file(FILE).unwrap().deep.is_none());
            assert_eq!(state(&s).names.len(), 1, "nobody is shown the old bytes");
        }
    }
}

#[test]
fn the_log_directory_is_asked_for_once_the_record_is_synced_and_the_slot_is_free() {
    for row in [Row::Seal, Row::Batch, Row::SealedBad, Row::BadTrailer] {
        let asked: Arc<Mutex<Vec<Vec<Lost>>>> = Arc::default();
        let watched = |s: &Store| {
            let (fs, slot, asked) = (s.r.fs.clone(), s.slot.clone(), asked.clone());
            let manifest = s.r.dir.join(kvik_log::store::MANIFEST);
            Parts {
                intervals: Box::new(|_| Some(HashMap::new())),
                job: None,
                report: Some(report(s)),
                reread: Box::new(move |l| {
                    assert!(slot.drive().is_ok(), "the slot is free");
                    assert_eq!(fs.read_durable(&manifest), fs.read(&manifest));
                    let c = slot.drive().unwrap().appender().catalogue().clone();
                    assert_eq!(c.file(FILE).unwrap().restatement, 1);
                    asked.lock().unwrap().push(l.to_vec());
                }),
            }
        };
        let s = store(row, "asked");
        let mut e = turn(&s);
        e.rebuild_with(watched(&s));
        fail_the_record(&s, &mut e);
        assert!(asked.lock().unwrap().is_empty(), "{row:?}: no record");
        drop(e);
        s.r.fs.restart();
        let s = s.reopen();
        let mut e = turn(&s);
        e.rebuild_with(watched(&s));
        settle(&s, &mut e);
        let want: Vec<Lost> = match row {
            Row::Batch | Row::SealedBad => vec![((1, 5), (1, 8))],
            Row::Seal | Row::BadTrailer => Vec::new(),
        };
        assert_eq!(
            *asked.lock().unwrap(),
            [want],
            "{row:?}: the resumed one too"
        );
    }
}
