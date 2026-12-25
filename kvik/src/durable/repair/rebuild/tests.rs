//! The rebuild over a real manifest and an in-memory file system, stepped by hand.

use std::collections::BTreeMap;

use kvik_files::corruption::Corruption;
use kvik_files::record::{Body, OUTCOME_REBUILT_IN_PLACE};
use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use kvik_log::fs::FaultOp;
use kvik_log::manifest::LostRange;
use kvik_log::store::{LOG_DIR, MANIFEST};
use kvik_log::writer::DESCRIBE_RETRY_MAX;
use kvik_log::writer::share::Background;

use super::*;
use crate::durable::compact::{Plan as Run, Stall, next_run};
use crate::durable::repair::copy::CopyAnswer;
use crate::durable::repair::segment::Examine;
use crate::durable::repair::segment::loss_tests::{FILE, ID, Judged, Store};
use crate::durable::repair::segment::tests::{Rig, SEG, STORE, T0, run, sha};

/// What is wrong with the segment (the examination's rows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Row {
    /// 2: its seal blocks were damaged after it was listed.
    Seal,
    /// 3: a batch was.
    Batch,
    /// 4b: it was sealed and listed with a batch that does not verify.
    SealedBad,
    /// It was listed with a trailer that does not verify, and no loss names it.
    BadTrailer,
}

pub(super) const ROWS: [Row; 4] = [Row::Seal, Row::Batch, Row::SealedBad, Row::BadTrailer];

pub(super) fn store(row: Row, name: &str) -> Store {
    let s = Store::new(&format!("rebuild-{name}-{row:?}"));
    s.r.fs.sync_dir(&s.r.dir.join(LOG_DIR)).unwrap();
    match row {
        Row::Seal | Row::Batch => s.list(),
        Row::SealedBad => {
            s.damage(1);
            s.list();
        }
        Row::BadTrailer => {
            s.r.damage_seal();
            s.list();
        }
    }
    match row {
        Row::Seal => s.r.damage_seal(),
        Row::Batch => s.damage(1),
        _ => {}
    }
    s
}

/// Where the chunk job stands: the planner's stall, or the one its run meets at the segment.
pub(super) fn stall(s: &Store) -> Option<Stall> {
    let d = s.slot.drive().unwrap();
    let c = d.appender().catalogue();
    match next_run(&s.r.fs, &s.r.dir, &STORE, c, u64::MAX).unwrap() {
        Run::Stalled(s) => Some(s),
        Run::Run(v) => admitted(&s.r.bytes(), &ID, &v[0].gaps)
            .err()
            .map(|cause| Stall {
                generation: 1,
                file_id: SEG,
                cause,
            }),
        Run::Idle => None,
    }
}

pub(super) fn report(s: &Store) -> Reports {
    let r = Reports::default();
    lock(&r).halt = stall(s).map(Halt::Stalled);
    r
}

/// The examination of a run whose job stalled where [`stall`] says.
pub(super) fn turn(s: &Store) -> Examine {
    s.rebuilding(false, HashMap::new(), Some(report(s)))
}

/// Steps `e` through its back-offs.
pub(super) fn settle(s: &Store, e: &mut Examine) {
    for _ in 0..4 {
        run(e);
        s.r.clock.advance(DESCRIBE_RETRY_MAX);
    }
}

pub(super) fn turns(s: &Store) {
    settle(s, &mut turn(s));
}

/// What a store says of the segment and what lies beside it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct State {
    pub(super) bytes: Vec<u8>,
    pub(super) description: FileDescription,
    pub(super) restatement: u32,
    pub(super) losses: Vec<LostRange>,
    pub(super) findings: Vec<Corruption>,
    pub(super) finding: Option<u64>,
    pub(super) restated: usize,
    pub(super) names: Vec<String>,
}

pub(super) fn state(s: &Store) -> State {
    let c = s.catalogue();
    let e = c.file(FILE).unwrap();
    let mut names: Vec<_> =
        s.r.fs
            .paths()
            .iter()
            .filter(|p| p.parent() == Some(&s.r.dir.join(LOG_DIR)))
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_owned())
            .collect();
    names.sort();
    State {
        bytes: s.r.bytes(),
        description: e.description.clone(),
        restatement: e.restatement,
        losses: s.losses(),
        findings: c.findings().collect(),
        finding: c.hot_finding(FILE),
        restated: restated_records(s),
        names,
    }
}

fn restated_records(s: &Store) -> usize {
    let of = |b: &Body| matches!(b, Body::Acknowledgement(a) if a.outcome == Some(OUTCOME_REBUILT_IN_PLACE));
    s.image()
        .records
        .iter()
        .filter(|p| of(&p.record.body))
        .count()
}

pub(super) fn kept_path(s: &Store, epoch: u64) -> PathBuf {
    kept(&s.r.path(), epoch)
}

pub(super) fn planned(old: &[u8]) -> Vec<u8> {
    plan(old, &ID, &HashMap::new()).unwrap().bytes(old)
}

/// The job takes the segment as it is now.
pub(super) fn taken(s: &Store) -> bool {
    let d = s.slot.drive().unwrap();
    let c = d.appender().catalogue();
    let plan = next_run(&s.r.fs, &s.r.dir, &STORE, c, u64::MAX).unwrap();
    matches!(plan, Run::Run(v) if admitted(&s.r.bytes(), &ID, &v[0].gaps).is_ok())
}

#[test]
fn each_row_ends_as_the_planned_file_under_one_restatement_and_the_job_takes_it() {
    for row in ROWS {
        let s = store(row, "ends");
        let old = s.r.bytes();
        assert!(!taken(&s), "{row:?}");
        turns(&s);
        let got = state(&s);
        assert_eq!(got.bytes, planned(&old), "{row:?}");
        assert_eq!(got.description.hash, sha(&got.bytes), "{row:?}");
        assert_eq!((got.restatement, got.restated), (1, 1), "{row:?}");
        assert_eq!(got.finding, None, "{row:?}: the finding is cleared");
        assert_eq!(
            got.losses.len(),
            usize::from(matches!(row, Row::Batch | Row::SealedBad))
        );
        assert!(taken(&s), "{row:?}");
        let found = matches!(row, Row::Seal | Row::Batch);
        assert_eq!(got.findings.len(), usize::from(found), "{row:?}");
        assert_eq!(
            got.names.len(),
            1 + usize::from(found),
            "{row:?}: {:?}",
            got.names
        );
        if let [Corruption::File { epoch, .. }] = got.findings[..] {
            assert_eq!(s.r.fs.read(&kept_path(&s, epoch)).unwrap(), old, "{row:?}");
        }
    }
}

#[test]
fn the_rebuild_changes_no_byte_of_a_surviving_batch() {
    for lost in 0..3usize {
        let s = store(Row::Seal, &format!("bytes-{lost}"));
        s.damage(lost);
        let old = s.r.bytes();
        turns(&s);
        let new = s.r.bytes();
        let mut ends = s.r.offsets.clone();
        ends.push(s.r.seal);
        for k in (0..3).filter(|k| *k != lost) {
            let (a, z) = (ends[k] as usize, ends[k + 1] as usize);
            assert_eq!(new[a..z], old[a..z], "batch {k} with {lost} lost");
        }
        let l = &s.losses()[0];
        let gone = l.offset as usize..(l.offset + l.length) as usize;
        if lost < 2 {
            assert!(new[gone].iter().all(|b| *b == 0), "{lost}");
        } else {
            assert!(new.len() < old.len());
        }
        let hull = [((1, 5), (1, 12)), ((1, 1), (1, 12)), ((1, 1), (1, 8))][lost];
        assert_eq!(state(&s).description.range, Some(hull));
        assert!(taken(&s), "{lost}");
    }
}

#[test]
fn a_rebuilt_segment_rebuilds_to_itself() {
    for row in ROWS {
        let s = store(row, "fixed");
        turns(&s);
        let once = state(&s);
        assert_eq!(planned(&once.bytes), once.bytes, "{row:?}");
        s.r.fs.clear_ops();
        turns(&s);
        assert_eq!(state(&s), once, "{row:?}");
        assert_eq!(s.r.fs.ops(), [], "{row:?}: nothing is written");
        let s = s.reopen();
        s.r.fs.clear_ops();
        turns(&s);
        assert_eq!(state(&s), once, "{row:?}: across a start");
        assert_eq!(s.r.fs.ops(), [], "{row:?}: nothing is written");
    }
}

#[test]
fn grown_damage_goes_back_to_the_region_record() {
    let s = store(Row::Batch, "grown");
    let mut e = turn(&s);
    while s.losses().is_empty() {
        e.step();
    }
    s.damage(2);
    settle(&s, &mut e);
    let l = s.losses();
    assert_eq!(l.len(), 2, "recorded by the examination first");
    assert!(l[1].extends);
    assert_eq!((l[1].first.1, l[1].last.1), (5, 12));
    let got = state(&s);
    assert_eq!(got.description.range, Some(((1, 1), (1, 4))));
    assert_eq!(got.restated, 1);
}

/// The described file has no finding: one damaged since goes back for its `0x26`, which keeps its bytes.
#[test]
fn a_described_file_damaged_before_the_rebuilds_read_gets_its_finding_first() {
    let s = store(Row::SealedBad, "damaged-since");
    let mut e = turn(&s);
    while s.losses().is_empty() {
        e.step();
    }
    s.r.damage_seal();
    let old = s.r.bytes();
    settle(&s, &mut e);
    let got = state(&s);
    assert_eq!((s.quarantines(), got.restated), (1, 1));
    let [Corruption::File { epoch, .. }] = got.findings[..] else {
        panic!("{got:?}");
    };
    assert_eq!(s.r.fs.read(&kept_path(&s, epoch)).unwrap(), old);
}

#[test]
fn a_file_that_keeps_an_unrecorded_byte_is_read_a_bounded_number_of_times() {
    // The rebuild alone, with no examination to record what is lost.
    let s = store(Row::Batch, "unrecorded");
    let mut r = Rebuild::new(Parts {
        intervals: Box::new(|_| Some(HashMap::new())),
        job: None,
        report: None,
        reread: Box::new(|_| {}),
    });
    let mut segments = s.segments(false);
    let mut backs = 0;
    for _ in 0..10 {
        r.hand(SEG);
        while r.next(0) != Next::Idle {
            let did = r.step(&mut ctx(&s, &mut segments));
            backs += u32::from(did == Did::Back(SEG));
        }
    }
    assert_eq!(backs, BACKS);
    assert_eq!(state(&s).restated, 0);
}

fn ctx<'a>(s: &'a Store, segments: &'a mut dyn Segments) -> Ctx<'a> {
    Ctx {
        fs: &s.r.fs,
        dir: &s.r.dir,
        store_id: STORE,
        clock: &s.r.clock,
        segments,
    }
}

#[test]
fn a_segment_a_copy_may_come_for_is_not_rebuilt() {
    for row in [Row::Seal, Row::Batch] {
        let s = store(row, "may-come");
        let old = s.r.bytes();
        // The loss is recorded; then a backup is attached whose copy may come.
        settle(&s, &mut s.examined());
        let answer = Arc::new(Mutex::new(CopyAnswer::MayCome));
        let mut e = s.rebuilding(true, HashMap::new(), None);
        e.over(Box::new(Judged {
            slot: s.segments(true),
            answer: answer.clone(),
        }));
        settle(&s, &mut e);
        assert_eq!(s.r.bytes(), old, "{row:?}");
        assert_eq!(state(&s).names.len(), 1, "{row:?}");
        *answer.lock().unwrap() = CopyAnswer::NoCopy;
        settle(&s, &mut e);
        assert_eq!(state(&s).restated, 1, "{row:?}: judged lost");
    }
}

#[test]
fn a_copy_that_may_come_only_now_stops_the_swap() {
    let s = store(Row::Batch, "may-come-late");
    let old = s.r.bytes();
    let answer = Arc::new(Mutex::new(CopyAnswer::NoCopy));
    let mut e = turn(&s);
    e.over(Box::new(Judged {
        slot: s.segments(false),
        answer: answer.clone(),
    }));
    while s.r.fs.read(&copy_tmp(&s.r.path())).is_none() {
        e.step();
    }
    *answer.lock().unwrap() = CopyAnswer::MayCome;
    settle(&s, &mut e);
    assert_eq!(s.r.bytes(), old);
    assert_eq!(state(&s).names.len(), 1, "the side file is removed");
    assert_eq!(state(&s).restated, 0);
}

#[test]
fn the_described_file_waits_for_no_copy() {
    for row in [Row::SealedBad, Row::BadTrailer] {
        let s = store(row, "attached");
        settle(
            &s,
            &mut s.rebuilding(true, HashMap::new(), Some(report(&s))),
        );
        assert_eq!(
            state(&s).restated,
            1,
            "{row:?}: a copy holds the same bytes"
        );
    }
}

/// Whether the compacted file is live or retired, it counts what the segment held.
#[test]
fn a_segment_a_retired_compacted_file_names_is_not_rebuilt() {
    for row in ROWS {
        let s = store(row, "counted");
        let of = kvik_files::desc::FileDescription {
            kind: kvik_files::desc::kind::COMPACTED,
            class: kvik_files::desc::FileClass::Current,
            generation: 1,
            file_id: 9,
            range: Some(((1, 1), (1, 12))),
            hash: [9; 32],
            inputs: vec![FILE],
        };
        s.append(Body::Publish(kvik_files::record::Publish {
            retired: vec![of],
            ..Default::default()
        }));
        let was = state(&s).bytes;
        turns(&s);
        let got = state(&s);
        assert_eq!((got.bytes, got.restated), (was, 0), "{row:?}");
        assert_eq!(got.names.len(), 1, "{row:?}");
    }
}

#[test]
fn a_segment_with_no_surviving_batch_stays_with_its_loss_recorded() {
    let s = store(Row::Batch, "empty");
    s.damage(0);
    s.damage(2);
    let old = s.r.bytes();
    turns(&s);
    let got = state(&s);
    assert_eq!((got.bytes, got.restated), (old, 0));
    assert_eq!(got.losses.len(), 1);
    assert!(got.finding.is_some());
}

#[test]
fn a_file_system_that_cannot_drop_its_cache_rebuilds_nothing() {
    let s = store(Row::Seal, "cache");
    s.r.fs.without_cache_drop(true);
    turns(&s);
    assert_eq!(state(&s).restated, 0);
    let s = store(Row::Seal, "cache-late");
    let mut e = turn(&s);
    while s.r.fs.read(&copy_tmp(&s.r.path())).is_none() {
        e.step();
    }
    s.r.fs.without_cache_drop(true);
    settle(&s, &mut e);
    assert_eq!(state(&s).restated, 0, "the read-back may be the cache's");
    assert_eq!(state(&s).names.len(), 1);
}

#[test]
fn a_file_system_without_second_names_rebuilds_nothing() {
    let s = store(Row::Batch, "links");
    let old = s.r.bytes();
    s.r.fs
        .fail_nth(FaultOp::Link, LOG_DIR, 0, std::io::ErrorKind::Unsupported);
    turns(&s);
    let got = state(&s);
    assert_eq!((got.bytes, got.names.len(), got.restated), (old, 1, 0));
}

#[test]
fn a_rebuild_waits_until_the_interval_lengths_are_known() {
    let s = store(Row::Seal, "lengths");
    let known = Arc::new(Mutex::new(false));
    let mut e = turn(&s);
    let k = known.clone();
    e.rebuild_with(Parts {
        intervals: Box::new(move |at| {
            assert_eq!(at, (1, 12), "asked up to the segment's last position");
            k.lock().unwrap().then(|| {
                let l = IntervalLength::Fixed {
                    length: 500,
                    phase: 0,
                };
                HashMap::from([(1, l)])
            })
        }),
        job: None,
        report: Some(report(&s)),
        reread: Box::new(|_| {}),
    });
    settle(&s, &mut e);
    assert_eq!(state(&s).restated, 0);
    *known.lock().unwrap() = true;
    settle(&s, &mut e);
    assert_eq!(index(&s), BTreeMap::from([(1, T0 + 11 + 500)]));
}

/// Each series' greatest reach in the segment's index.
fn index(s: &Store) -> BTreeMap<u32, i64> {
    let bytes = s.r.bytes();
    let r = scan(&bytes, &ID, ScanLimit::End).unwrap();
    let i = r.seal.unwrap().index.flatten().unwrap();
    i.records.iter().map(|r| (r.series_id, r.max_t)).collect()
}

#[test]
fn a_series_the_registry_lacks_reaches_to_its_last_fact() {
    let s = store(Row::Seal, "unregistered");
    turns(&s);
    assert_eq!(index(&s), BTreeMap::from([(1, T0 + 11)]));
}

#[test]
fn a_crash_before_the_record_in_row_4b_ends_with_one_restatement_and_no_finding() {
    let s = store(Row::SealedBad, "c6");
    let old = s.r.bytes();
    let mut e = turn(&s);
    fail_the_record(&s, &mut e);
    let epoch = 1 + s.image().records.last().unwrap().record.epoch;
    drop(e);
    s.r.fs.restart();
    s.r.fs.power_loss();
    let s = s.reopen();
    let mid = state(&s);
    assert_eq!(mid.bytes, planned(&old), "renamed");
    assert_eq!(mid.description.hash, sha(&old), "not recorded");
    assert_eq!(s.r.fs.read(&kept_path(&s, epoch - 1)).unwrap(), old);
    turns(&s);
    let got = state(&s);
    assert_eq!((got.restated, got.findings), (1, Vec::new()));
    assert_eq!(got.description.hash, sha(&got.bytes));
    assert_eq!(got.names.len(), 1, "the link is gone");
}

/// Steps until the swap is due, then lets the record's write fail.
pub(super) fn fail_the_record(s: &Store, e: &mut Examine) {
    while s.r.fs.read(&copy_tmp(&s.r.path())).is_none() {
        e.step();
    }
    s.r.fs
        .fail_nth(FaultOp::Write, MANIFEST, 0, std::io::ErrorKind::Other);
    run(e);
}

#[test]
fn a_row_4b_segment_is_rebuilt_after_a_restart_before_the_swap() {
    let s = store(Row::SealedBad, "restart");
    // The first run only records the loss; the second knows of no stall.
    assert_eq!(s.examined().examined(SEG).map(|x| x.row()), Some(4));
    assert_eq!(s.losses().len(), 1);
    let s = s.reopen();
    settle(&s, &mut s.rebuilding(false, HashMap::new(), None));
    assert_eq!(state(&s).restated, 1);
}

#[test]
fn a_segment_the_planner_stalls_at_under_its_recorded_hash_is_rebuilt() {
    let s = store(Row::BadTrailer, "stalled");
    let old = s.r.bytes();
    settle(&s, &mut s.rebuilding(false, HashMap::new(), None));
    assert_eq!(s.r.bytes(), old, "nothing names it");
    let mut e = turn(&s);
    fail_the_record(&s, &mut e);
    assert_eq!(s.r.bytes(), planned(&old), "renamed");
    drop(e);
    s.r.fs.restart();
    let s = s.reopen();
    assert_eq!(
        s.r.bytes(),
        old,
        "nothing would keep the job from the new file"
    );
    assert_eq!(state(&s).names.len(), 1);
    turns(&s);
    let got = state(&s);
    assert_eq!((got.restated, got.names.len()), (1, 1));
    assert_eq!(got.bytes, planned(&old));
    assert!(got.findings.is_empty());
}

#[test]
fn a_segment_nothing_names_goes_back_before_the_slot_does_when_its_name_cannot_be_synced() {
    let s = store(Row::BadTrailer, "undo");
    let old = s.r.bytes();
    let mut e = turn(&s);
    s.r.fs
        .fail_nth(FaultOp::SyncDir, LOG_DIR, 1, std::io::ErrorKind::Other);
    run(&mut e);
    assert_eq!(s.r.bytes(), old);
    settle(&s, &mut e);
    assert_eq!(state(&s).restated, 1);
}

#[test]
fn a_new_name_that_cannot_be_synced_is_recorded_only_after_it_is() {
    for row in [Row::Seal, Row::Batch, Row::SealedBad] {
        let s = store(row, "unsynced");
        let mut e = turn(&s);
        s.r.fs
            .fail_nth(FaultOp::SyncDir, LOG_DIR, 1, std::io::ErrorKind::Other);
        run(&mut e);
        assert_eq!(state(&s).restated, 0, "{row:?}");
        s.r.fs.clear_ops();
        settle(&s, &mut e);
        let ops: Vec<_> = s.r.fs.ops().iter().map(|o| o.op).collect();
        assert_eq!(ops[0], FaultOp::SyncDir, "{row:?}: {ops:?}");
        assert!(!ops.contains(&FaultOp::Rename), "{row:?}: no second write");
        assert_eq!(state(&s).restated, 1, "{row:?}");
    }
}

#[test]
fn a_row_4b_link_left_by_a_crash_is_removed_at_the_next_start() {
    let s = store(Row::SealedBad, "link");
    s.r.fs
        .fail_nth(FaultOp::Remove, ".damaged-", 0, std::io::ErrorKind::Other);
    turns(&s);
    assert_eq!(state(&s).restated, 1);
    assert_eq!(state(&s).names.len(), 2);
    let s = s.reopen();
    assert_eq!(state(&s).names.len(), 1);
}

#[test]
fn a_link_left_beside_a_segment_released_since_is_removed_at_the_next_start() {
    let s = store(Row::SealedBad, "link-released");
    s.r.fs
        .fail_nth(FaultOp::Remove, ".damaged-", 0, std::io::ErrorKind::Other);
    turns(&s);
    let released = Residence {
        segments: vec![state(&s).description],
        residence: RELEASED_NO_COPY,
    };
    s.append(released.to_body());
    s.r.fs.remove_file(&s.r.path()).unwrap();
    let in_log = |s: &Store| s.r.fs.read_dir(&s.r.dir.join(LOG_DIR)).unwrap().len();
    assert_eq!(in_log(&s), 1);
    assert_eq!(in_log(&s.reopen()), 0);
}

#[test]
fn a_kept_segment_stays_until_its_finding_is_seen() {
    use crate::durable::compact::job::GRACE;
    use crate::durable::repair_copy::{kept_name, sweep_kept};
    let s = store(Row::Batch, "kept");
    turns(&s);
    let s = s.reopen();
    let got = state(&s);
    let [seen @ Corruption::File { epoch, .. }] = got.findings[..] else {
        panic!("{got:?}");
    };
    let sweep = |s: &Store| sweep_kept(&s.r.fs, &s.r.dir, &s.catalogue(), GRACE);
    assert_eq!(sweep(&s), Some(GRACE), "asked again");
    let name = kept_name(&got.description, epoch).unwrap();
    assert!(name.starts_with(LOG_DIR), "{name:?}");
    assert!(s.r.fs.read(&s.r.dir.join(&name)).is_some());
    s.slot
        .drive()
        .unwrap()
        .acknowledge(Vec::new(), vec![seen], T0)
        .unwrap();
    assert_eq!(sweep(&s), None);
    assert_eq!(state(&s).names.len(), 1);
}

#[test]
fn a_side_file_whose_sync_lied_is_written_again_and_counted() {
    let s = store(Row::Batch, "lied");
    let old = s.r.bytes();
    let tmp = copy_tmp(&s.r.path());
    let mut e = turn(&s);
    while s.r.fs.read(&tmp).is_none() {
        e.step();
    }
    s.r.fs.poke(&tmp, s.r.offsets[2] as usize, &[0; 8]);
    run(&mut e);
    assert_eq!((s.r.bytes(), s.r.fs.read(&tmp)), (old.clone(), None));
    assert_eq!(e.bad_writes(), 1);
    settle(&s, &mut e);
    assert_eq!(s.r.bytes(), planned(&old));
    assert_eq!(e.bad_writes(), 1);
}

#[test]
fn a_side_file_the_job_would_not_take_is_never_swapped_in() {
    let s = store(Row::Batch, "admission");
    s.examined();
    let old = s.r.bytes();
    let mut r = Rebuild::new(Parts {
        intervals: Box::new(|_| Some(HashMap::new())),
        job: None,
        report: None,
        reread: Box::new(|_| {}),
    });
    let mut segments = s.segments(false);
    r.hand(SEG);
    while !matches!(r.work.as_ref().map(|w| &w.phase), Some(Phase::Check(..))) {
        r.step(&mut ctx(&s, &mut segments));
    }
    // The hash is the one written; the losses no longer hold what the file leaves out.
    if let Some(Phase::Check(_, v, _)) = r.work.as_mut().map(|w| &mut w.phase) {
        v.gaps = Gaps::default();
    }
    r.step(&mut ctx(&s, &mut segments));
    assert_eq!(r.next(0), Next::Idle);
    assert_eq!((r.bad_writes, s.r.bytes()), (1, old));
    assert_eq!(state(&s).names.len(), 1);
}

#[test]
fn a_full_disk_at_each_write_removes_the_side_file_and_records_nothing() {
    for op in [FaultOp::Create, FaultOp::Write, FaultOp::Sync] {
        let s = store(Row::Batch, &format!("full-{op:?}"));
        let old = s.r.bytes();
        s.r.fs
            .fail_nth(op, ".copy.tmp", 0, std::io::ErrorKind::StorageFull);
        let mut e = turn(&s);
        run(&mut e);
        let got = state(&s);
        assert_eq!(
            (got.bytes, got.names.len(), got.restated),
            (old, 1, 0),
            "{op:?}"
        );
        settle(&s, &mut e);
        assert_eq!(state(&s).restated, 1, "{op:?}: once there is room");
    }
}

#[test]
fn a_sharing_error_at_the_rename_is_tried_again() {
    let s = store(Row::Batch, "sharing");
    let old = s.r.bytes();
    s.r.fs.fail_nth(
        FaultOp::Rename,
        LOG_DIR,
        0,
        std::io::ErrorKind::ResourceBusy,
    );
    let mut e = turn(&s);
    run(&mut e);
    assert_eq!((s.r.bytes(), state(&s).restated), (old, 0));
    assert!(state(&s).finding.is_some());
    settle(&s, &mut e);
    assert_eq!(state(&s).restated, 1);
}

#[test]
fn a_store_that_cannot_write_leaves_the_unrecorded_state_for_the_run_that_can() {
    for row in [Row::Seal, Row::Batch, Row::SealedBad] {
        let s = store(row, "read-only");
        let mut e = turn(&s);
        fail_the_record(&s, &mut e);
        let mid = state(&s);
        s.r.fs.clear_ops();
        settle(&s, &mut e);
        assert_eq!(s.r.fs.ops(), [], "{row:?}: a faulted store writes nothing");
        assert_eq!(state(&s), mid, "{row:?}");
        assert!(!taken(&s), "{row:?}");
        drop(e);
        let s = s.reopen();
        turns(&s);
        assert_eq!(state(&s).restated, 1, "{row:?}");
    }
}

#[test]
fn a_file_replaced_while_its_side_file_waits_is_judged_anew() {
    let s = store(Row::Batch, "tmp-replaced");
    let tmp = copy_tmp(&s.r.path());
    let mut e = turn(&s);
    while s.r.fs.read(&tmp).is_none() {
        e.step();
    }
    e.step();
    s.r.fs.remove_file(&tmp).unwrap();
    let old = s.r.bytes();
    e.step();
    assert_eq!(s.r.bytes(), old);
    settle(&s, &mut e);
    assert_eq!(state(&s).restated, 1);
}

/// The uploads of the store as a backup's driver would make them.
fn uploads(s: &Store) -> Vec<kvik_backup::upload::Step> {
    use kvik_backup::LocalStore;
    use kvik_backup::fake::{DirectPort, MemSink, TestEnvelope, block_on};
    use kvik_backup::keys::Keys;
    use kvik_backup::upload::{BackupDriver, UploadConfig, Uploader};
    use kvik_files::appender::{Appender, Opened};
    use kvik_log::fs::OpenMode;
    use std::time::Duration;
    let fs = s.r.fs.snapshot();
    let f = fs
        .open(&s.r.dir.join(kvik_log::store::STORE), OpenMode::CreateNew)
        .unwrap();
    f.write_at(b"descriptor", 0).unwrap();
    let Ok(Opened::Ready(a)) = Appender::open(&fs, &s.r.dir, STORE, 0) else {
        panic!("corrupt");
    };
    let local = LocalStore {
        fs: Arc::new(fs),
        dir: s.r.dir.clone(),
    };
    let mut u = Uploader::new(
        MemSink::default(),
        TestEnvelope::new([3; 32]),
        Keys::new(STORE),
        local.clone(),
        DirectPort::new(*a, local, STORE, T0),
        UploadConfig {
            max_object: 1 << 30,
            retry_first: Duration::from_secs(1),
            retry_max: Duration::from_secs(1),
        },
    );
    (0..40)
        .map(|k| block_on(u.step(Duration::from_secs(k))))
        .collect()
}

#[test]
fn a_rebuilt_segment_is_not_taken_before_its_record() {
    use kvik_backup::upload::{Step, UploadError};
    for row in [Row::Batch, Row::SealedBad] {
        let s = store(row, "not-taken");
        let mut e = turn(&s);
        fail_the_record(&s, &mut e);
        drop(e);
        s.r.fs.restart();
        let s = s.reopen();
        assert_ne!(state(&s).description.hash, sha(&s.r.bytes()), "{row:?}");
        assert!(
            uploads(&s).iter().any(
                |u| matches!(u, Step::Failed(UploadError::LocalHash { file }) if *file == FILE)
            ),
            "{row:?}: no upload"
        );
        let hash = state(&s).description.hash;
        let back = swap_file::read_back(&s.r.fs, &s.r.path(), hash).unwrap();
        assert!(!back.matched, "{row:?}: no release by its read-back");
        assert!(!taken(&s), "{row:?}: no compaction");
        turns(&s);
        assert!(taken(&s), "{row:?}");
        assert!(
            !uploads(&s).iter().any(|u| matches!(u, Step::Failed(_))),
            "{row:?}: uploaded once recorded"
        );
    }
}

#[test]
fn a_piece_wise_side_file_equals_the_plan_whole() {
    let r = Rig::new("pieces");
    let old = r.bytes();
    let p = plan(&old, &ID, &HashMap::new()).unwrap();
    let mut fill = |at: u64, buf: &mut [u8]| {
        p.read_at(&old, at, buf);
    };
    swap_file::write_side(&r.fs, &r.path(), p.len(), &mut fill).unwrap();
    assert_eq!(r.fs.read(&copy_tmp(&r.path())).unwrap(), p.bytes(&old));
}
