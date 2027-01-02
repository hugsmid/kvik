//! The manifest rebuild at a writer's open (restore design Amendments 2 and 3, B.6 and C.7).

use kvik_files::rebuild::{
    Finality, LocalFile, LocalState, Place, Verdict, Verifier, rebuild_manifest,
};

use super::super::corrupt_start::{NoContext, rebuild_if_corrupt};
use super::super::local_scan::scan;
use super::released_start::{describe, sealed_names, sealed_store};
use super::*;
use crate::error::{OpenError, WriteError};
use crate::health::Reason;

mod sweep;
mod withdrawn;

/// Never consulted here: the rebuild below lists no local file.
struct Unused;

impl Verifier for Unused {
    fn verify(&self, _: &[&LocalFile], _: &[&LocalFile]) -> Verdict {
        unreachable!("no local file is listed")
    }
}

/// Corrupts the record before the last two appended ones: a valid record follows it.
fn corrupt(fs: &MemFs, dir: &Path, store_id: &[u8; 16]) {
    let image = read_image(&manifest_bytes(fs, dir), store_id).unwrap();
    let middle = image.records[image.records.len() - 2].offset;
    fs.poke(&dir.join(MANIFEST), middle as usize + 20, b"\xff\xff");
    assert!(read_manifest(&manifest_bytes(fs, dir), store_id).is_err());
}

/// A shut store whose manifest has a corrupt record, with a temporary and an invalid unnamed file in `data/`.
fn corrupt_store(name: &str) -> (Rig, [u8; 16]) {
    let r = rig(name, true);
    let w = Writer::open(&r.config).unwrap();
    let mut d = slot(&w).wait().unwrap();
    d.append(Body::Empty, 6).unwrap();
    d.append(Body::Empty, 7).unwrap();
    let store_id = w.store_id;
    drop(d);
    w.shutdown().unwrap();
    drop(w);
    r.fs.open(&r.dir.join("data").join("x.tmp"), OpenMode::CreateNew)
        .unwrap();
    r.fs.open(&final_path(&r.dir, 0, 0xff), OpenMode::CreateNew)
        .unwrap();
    corrupt(&r.fs, &r.dir, &store_id);
    (r, store_id)
}

/// A shut store with two sealed segments named by a valid record, the lower one compacted to outputs under final
/// names that no record names (a run stopped before its publish record), and a corrupt record after.
fn unnamed_run_store(name: &str) -> (Rig, [u8; 16], Vec<PathBuf>) {
    let (r, store_id, finals) = unnamed_run_store_intact(name);
    corrupt(&r.fs, &r.dir, &store_id);
    (r, store_id, finals)
}

/// [`unnamed_run_store`] before its record is corrupted.
fn unnamed_run_store_intact(name: &str) -> (Rig, [u8; 16], Vec<PathBuf>) {
    let (r, w, _) = sealed_store(name, 2);
    let store_id = w.store_id;
    let names = sealed_names(&r);
    let descs: Vec<FileDescription> = names.iter().map(|n| describe(&r, store_id, n)).collect();
    let top = descs.last().unwrap().range.unwrap().1;
    until("the mark past the sealed segments", || {
        r.clock.advance(Duration::from_millis(100));
        synced(&w) >= top
    });
    let mut d = slot(&w).wait().unwrap();
    d.append(Body::Sealed(descs), 10).unwrap();
    let segs: Vec<_> = candidates(&*r.config.env.fs, &r.dir, &store_id)
        .unwrap()
        .into_iter()
        .filter(|c| c.file_id == names[0].file_id)
        .collect();
    let (set_aside, weeks) = (SetAside::new(vec![]), BTreeSet::new());
    let input = RunInput {
        fs: &*r.config.env.fs,
        dir: &r.dir,
        store_id,
        generation: names[0].generation,
        first_file_id: 1 << 40,
        run_id: None,
        created_at: 11,
        set_aside: &set_aside,
        weeks_merged: &weeks,
        registry: &|_| None,
    };
    let outputs = run(&input, &segs).unwrap();
    let mut finals = Vec::new();
    for o in &outputs {
        let to = final_path(&r.dir, o.id.generation, o.id.file_id);
        r.fs.rename(&o.path, &to).unwrap();
        finals.push(to);
    }
    r.fs.sync_dir(&r.dir.join("data")).unwrap();
    d.append(Body::Empty, 12).unwrap();
    d.append(Body::Empty, 13).unwrap();
    drop(d);
    w.shutdown().unwrap();
    drop(w);
    (r, store_id, finals)
}

fn tree(fs: &MemFs, but: &[PathBuf]) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    fs.paths()
        .into_iter()
        .filter(|p| !but.contains(p))
        .map(|p| {
            let b = fs.read(&p);
            (p, b)
        })
        .collect()
}

fn rebuilt_reason(w: &Writer) -> Option<(u64, bool)> {
    crate::durable::reasons::tests::agree(w);
    match w.health() {
        Health::Degraded { reasons } => reasons.into_iter().find_map(|r| match r {
            Reason::ManifestRebuilt { epoch, provisional } => Some((epoch, provisional)),
            _ => None,
        }),
        _ => None,
    }
}

#[test]
fn the_log_start_reads_a_manifest_the_rebuild_wrote() {
    let (r, store_id) = corrupt_store("q8273");
    let state = LocalState {
        files: &[],
        losses: &[],
        lease_epoch: 0,
        mark_file_id: 0,
    };
    let (appender, _) =
        rebuild_manifest(&r.fs, &r.dir, store_id, state, &Unused, Finality::Final, 1).unwrap();
    drop(appender);
    read_manifest(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    let w = Writer::open(&r.config).unwrap();
    w.shutdown().unwrap();
}

/// No start leaves a rebuild provisional while no copy source exists (Q-8272), so it is set by hand.
#[test]
fn no_segment_is_described_as_it_stands_while_a_provisional_rebuild_may_lack_records() {
    use super::super::super::repair::segment::hole::{Described, Stands};
    for finality in [Finality::Provisional, Finality::Final] {
        let provisional = matches!(finality, Finality::Provisional);
        let (r, store_id) = corrupt_store("describe-provisional");
        let state = LocalState {
            files: &[],
            losses: &[],
            lease_epoch: 0,
            mark_file_id: 0,
        };
        let (appender, _) =
            rebuild_manifest(&r.fs, &r.dir, store_id, state, &Unused, finality, 1).unwrap();
        assert_eq!(appender.holds(), provisional);
        let opening = super::super::Opening {
            appender: Some(appender),
            hold: None,
        };
        let m = opening.start(
            Box::new(|| (0, u64::MAX)),
            Default::default(),
            kvik_log::published::Published::new(),
            Default::default(),
            Default::default(),
        );
        let s = Stands {
            generation: 0,
            file_id: 1,
            hash: [7; 32],
            range: Some((1, 2)),
            held: vec![(1, 2)],
            spans: Vec::new(),
            sound: false,
        };
        let before = manifest_bytes(&r.fs, &r.dir);
        let mut d = m.slot.as_ref().unwrap().wait().unwrap();
        let got = d.describe_as_it_stands(&s, Default::default(), Default::default(), 2, &|_| {});
        let want = if provisional {
            Described::Refused
        } else {
            Described::Listed
        };
        assert_eq!(got.unwrap(), want);
        assert_eq!(manifest_bytes(&r.fs, &r.dir) == before, provisional);
    }
}

#[test]
fn a_corrupt_manifest_record_is_rebuilt_at_the_writers_open_and_the_store_starts_degraded() {
    let (r, store_id) = corrupt_store("rebuilt");
    let w = Writer::open(&r.config).unwrap();
    let bytes = manifest_bytes(&r.fs, &r.dir);
    read_manifest(&bytes, &store_id).unwrap();
    assert!(!read_image(&bytes, &store_id).unwrap().is_corrupt());
    let (epoch, provisional) = rebuilt_reason(&w).expect("manifest_rebuilt");
    assert!(!provisional);
    assert!(epoch > 0);
    assert_eq!(w.stats().log.manifest_rebuilds, 1);
    assert!(r.fs.read(&r.dir.join("data").join("x.tmp")).is_none());
    assert!(r.fs.read(&final_path(&r.dir, 0, 0xff)).is_some());
    w.shutdown().unwrap();
}

/// The records of a release may be among those the rebuild lost (Q-13814).
#[test]
fn a_store_whose_manifest_was_rebuilt_counts_as_one_that_may_have_released_log() {
    use crate::durable::tree::stretch::ever_released;
    let (r, store_id) = corrupt_store("rebuilt-released");
    let w = Writer::open(&r.config).unwrap();
    w.shutdown().unwrap();
    let bytes = manifest_bytes(&r.fs, &r.dir);
    let m = read_manifest(&bytes, &store_id).unwrap();
    assert!(kvik_log::manifest::released_prefix(&bytes, &m).is_none());
    assert!(ever_released(&r.dir, &r.config.env, &store_id).unwrap());
}

#[test]
fn a_rebuild_changes_no_file_but_the_manifest() {
    let (r, store_id, _) = unnamed_run_store("i14");
    let fs = r.fs.snapshot();
    let but = [r.dir.join(MANIFEST), r.dir.join("MANIFEST.new")];
    let before = tree(&fs, &but);
    assert!(
        rebuild_if_corrupt(&fs, &r.dir, store_id, 1)
            .unwrap()
            .is_some()
    );
    assert_eq!(tree(&fs, &but), before);
}

#[test]
fn the_rebuild_before_the_start_asks_no_verdict_and_touches_no_data_file() {
    let (r, store_id, _) = unnamed_run_store("i18");
    let fs = r.fs.snapshot();
    fs.clear_ops();
    rebuild_if_corrupt(&fs, &r.dir, store_id, 1)
        .unwrap()
        .unwrap();
    let ops = fs.ops();
    assert!(!ops.is_empty());
    for o in ops {
        let name = o.path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            o.path == r.dir || name == MANIFEST || name == "MANIFEST.new",
            "{o:?}"
        );
    }
}

#[test]
fn an_open_with_a_readable_manifest_writes_nothing_more_than_today() {
    let r = rig("i17", true);
    let w = Writer::open(&r.config).unwrap();
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    r.fs.clear_ops();
    assert!(
        rebuild_if_corrupt(&r.fs, &r.dir, store_id, 1)
            .unwrap()
            .is_none()
    );
    assert!(r.fs.ops().is_empty());
}

#[test]
fn a_fault_at_each_operation_of_the_rebuild_fails_the_open_and_leaves_the_manifest_as_found() {
    let (r, store_id) = corrupt_store("p10");
    let found = manifest_bytes(&r.fs, &r.dir);
    let probe = r.fs.snapshot();
    probe.clear_ops();
    rebuild_if_corrupt(&probe, &r.dir, store_id, 1)
        .unwrap()
        .unwrap();
    let ops = probe.ops();
    let rename = ops.iter().position(|o| o.op == FaultOp::Rename).unwrap();
    for (i, op) in ops[..=rename].iter().enumerate() {
        let filter = op.path.to_string_lossy().into_owned();
        let skip = ops[..i]
            .iter()
            .filter(|o| o.op == op.op && o.path == op.path)
            .count();
        let fs = r.fs.snapshot();
        fs.fail_nth(op.op, &filter, skip, std::io::ErrorKind::Other);
        let config = config_on(&fs, &r.clock, &r.dir, true);
        assert!(Writer::open(&config).is_err(), "fault {i} {op:?}");
        assert_eq!(manifest_bytes(&fs, &r.dir), found, "fault {i} {op:?}");
    }
}

#[test]
fn a_crash_at_each_write_of_the_rebuild_is_finished_by_the_next_open() {
    let (r, store_id) = corrupt_store("crash");
    let probe = r.fs.snapshot();
    probe.clear_ops();
    rebuild_if_corrupt(&probe, &r.dir, store_id, 1)
        .unwrap()
        .unwrap();
    let n = probe.ops().len();
    for k in 0..=n {
        let fs = r.fs.snapshot();
        fs.crash_after(k);
        let _ = rebuild_if_corrupt(&fs, &r.dir, store_id, 1);
        fs.power_loss();
        let mut config = config_on(&fs, &r.clock, &r.dir, true);
        config.env.reboot();
        let w = Writer::open(&config).unwrap();
        read_manifest(&manifest_bytes(&fs, &r.dir), &store_id).unwrap();
        assert!(rebuilt_reason(&w).is_some(), "crash after {k}");
        w.shutdown().unwrap();
    }
}

#[test]
fn acknowledging_a_rebuild_clears_degraded_health_and_survives_a_restart() {
    let (r, _) = corrupt_store("ack");
    let w = Writer::open(&r.config).unwrap();
    let (epoch, _) = rebuilt_reason(&w).unwrap();
    w.acknowledge_manifest_rebuild(epoch).unwrap();
    assert!(rebuilt_reason(&w).is_none());
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    assert!(rebuilt_reason(&w).is_none());
    assert_eq!(w.stats().log.manifest_rebuilds, 1);
    w.shutdown().unwrap();
}

/// Q-13121.
#[test]
fn a_start_that_ends_read_only_shows_the_rebuild_recorded_before_it() {
    let (r, _) = corrupt_store("read-only");
    let w = Writer::open(&r.config).unwrap();
    w.shutdown().unwrap();
    drop(w);
    let (op, other) = (FaultOp::SyncDir, std::io::ErrorKind::Other);
    r.fs.fail_nth(op, "/log", 0, other);
    let w = Writer::open(&r.config).unwrap();
    assert!(matches!(w.health(), Health::ReadOnly { .. }));
    assert_eq!(w.stats().log.manifest_rebuilds, 1);
}

#[test]
fn a_second_acknowledgement_is_a_no_op() {
    let (r, _) = corrupt_store("ack2");
    let w = Writer::open(&r.config).unwrap();
    let (epoch, _) = rebuilt_reason(&w).unwrap();
    w.acknowledge_manifest_rebuild(epoch).unwrap();
    let once = manifest_bytes(&r.fs, &r.dir);
    w.acknowledge_manifest_rebuild(epoch).unwrap();
    assert_eq!(manifest_bytes(&r.fs, &r.dir), once);
    w.shutdown().unwrap();
}

#[test]
fn an_acknowledgement_of_an_epoch_no_rebuild_has_is_a_no_op() {
    let (r, _) = corrupt_store("ack-unknown");
    let w = Writer::open(&r.config).unwrap();
    let before = manifest_bytes(&r.fs, &r.dir);
    w.acknowledge_manifest_rebuild(u64::MAX).unwrap();
    assert_eq!(manifest_bytes(&r.fs, &r.dir), before);
    assert!(rebuilt_reason(&w).is_some());
    let fresh = rig("ack-unknown-fresh", true);
    let clean = Writer::open(&fresh.config).unwrap();
    clean.acknowledge_manifest_rebuild(7).unwrap();
    clean.shutdown().unwrap();
    w.shutdown().unwrap();
}

#[test]
fn an_unacknowledged_rebuild_is_final_at_the_next_open_with_no_copy_source() {
    let (r, _) = corrupt_store("final");
    let w = Writer::open(&r.config).unwrap();
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    let (epoch, provisional) = rebuilt_reason(&w).unwrap();
    assert!(!provisional);
    assert!(!slot(&w).wait().unwrap().appender().holds());
    assert!(w.manifest.as_ref().unwrap().hold.is_none());
    assert!(!matches!(
        w.acknowledge_manifest_rebuild(epoch),
        Err(WriteError::NotFinal)
    ));
    w.shutdown().unwrap();
}

#[test]
fn an_unnamed_run_with_its_inputs_at_hand_is_held_and_its_inputs_stay_live() {
    let (r, store_id, finals) = unnamed_run_store("held");
    let rebuilt = rebuild_if_corrupt(&r.fs.snapshot(), &r.dir, store_id, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rebuilt.held.len(), finals.len());
    let w = Writer::open(&r.config).unwrap();
    let d = slot(&w).wait().unwrap();
    let c = d.appender().catalogue();
    for f in &rebuilt.held {
        assert!(c.file(*f).is_none());
    }
    let names = sealed_names(&r);
    assert!(
        c.file(FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: names[0].file_id
        })
        .is_some()
    );
    drop(d);
    w.shutdown().unwrap();
}

#[test]
fn an_open_that_rebuilt_removes_temporary_files_and_no_compacted_file() {
    let (r, _, finals) = unnamed_run_store("i19");
    let before: Vec<_> = finals.iter().map(|p| r.fs.read(p)).collect();
    r.fs.open(&r.dir.join("data").join("y.tmp"), OpenMode::CreateNew)
        .unwrap();
    let w = Writer::open(&r.config).unwrap();
    assert!(r.fs.read(&r.dir.join("data").join("y.tmp")).is_none());
    let after: Vec<_> = finals.iter().map(|p| r.fs.read(p)).collect();
    assert_eq!(after, before);
    assert!(after.iter().all(Option::is_some));
    w.shutdown().unwrap();
}

#[test]
fn a_held_output_holds_compaction_for_the_process_that_rebuilt() {
    let (r, _, _) = unnamed_run_store("p14");
    let w = Writer::open(&r.config).unwrap();
    assert!(matches!(
        w.manifest.as_ref().unwrap().hold,
        Some(Hold::Undecided)
    ));
    w.shutdown().unwrap();
}

#[test]
fn an_open_that_rebuilt_with_nothing_held_compacts_in_the_same_process() {
    let (r, _) = corrupt_store("nothing-held");
    let w = Writer::open(&r.config).unwrap();
    assert!(w.manifest.as_ref().unwrap().hold.is_none());
    w.shutdown().unwrap();
}

#[test]
fn the_start_after_a_rebuild_removes_a_held_output_and_ends_the_hold() {
    let (r, store_id, finals) = unnamed_run_store_intact("next-start");
    let before = sweep::rows(&r.fs, &r);
    corrupt(&r.fs, &r.dir, &store_id);
    let w = Writer::open(&r.config).unwrap();
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    assert!(w.manifest.as_ref().unwrap().hold.is_none());
    assert!(finals.iter().all(|p| r.fs.read(p).is_none()));
    assert!(!slot(&w).wait().unwrap().appender().holds());
    w.shutdown().unwrap();
    drop(w);
    assert_eq!(sweep::rows(&r.fs, &r), before);
}

#[test]
fn the_local_scan_lists_each_valid_file_once_with_its_place() {
    let (r, store_id, finals) = unnamed_run_store("scan");
    let q = r.dir.join("quarantine");
    let moved = q.join(finals[0].file_name().unwrap());
    r.fs.rename(&finals[0], &moved).unwrap();
    let files = scan(&r.fs, &r.dir, store_id).unwrap();
    let ids: BTreeSet<(u8, u64)> = files
        .iter()
        .map(|f| (f.description.kind, f.description.file_id))
        .collect();
    assert_eq!(ids.len(), files.len());
    for n in sealed_names(&r) {
        let f = files
            .iter()
            .find(|f| f.description.file_id == n.file_id)
            .unwrap();
        assert_eq!(f.place, Place::Hot);
        assert!(f.verified && f.layout.is_none());
    }
    let (_, id) = parse_final_name(&moved);
    let f = files.iter().find(|f| f.description.file_id == id).unwrap();
    assert_eq!(f.place, Place::Quarantine);
    assert!(f.layout.is_some());
    for p in &finals[1..] {
        let (_, id) = parse_final_name(p);
        let f = files.iter().find(|f| f.description.file_id == id).unwrap();
        assert_eq!(f.place, Place::Hot);
    }
}

#[test]
fn a_manifest_rebuild_beside_a_kept_damaged_file_lists_the_file_once() {
    let (r, store_id, finals) = unnamed_run_store("scan-side");
    let seg = sealed_names(&r)[0];
    let seg = r.dir.join(LOG_DIR).join(seg.to_string());
    for p in [&seg, &finals[0]] {
        let side = |s: &str| PathBuf::from(format!("{}{s}", p.display()));
        r.fs.hard_link(p, &side(".damaged-5")).unwrap();
        r.fs.hard_link(p, &side(".copy.tmp")).unwrap();
    }
    let files = scan(&r.fs, &r.dir, store_id).unwrap();
    let ids: BTreeSet<(u8, u64)> = files
        .iter()
        .map(|f| (f.description.kind, f.description.file_id))
        .collect();
    assert_eq!(ids.len(), files.len());
    assert_eq!(files.len(), sealed_names(&r).len() + finals.len());
}

fn parse_final_name(p: &Path) -> (u32, u64) {
    kvik_files::name::parse_compacted(&p.file_name().unwrap().to_string_lossy()).unwrap()
}

#[test]
fn a_file_that_does_not_verify_is_not_listed_and_is_kept() {
    let (r, store_id, finals) = unnamed_run_store("scan-bad");
    let bytes = r.fs.read(&finals[0]).unwrap();
    r.fs.poke(&finals[0], 0, b"\x00\x00\x00\x00");
    let (_, id) = parse_final_name(&finals[0]);
    let files = scan(&r.fs, &r.dir, store_id).unwrap();
    assert!(files.iter().all(|f| f.description.file_id != id));
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(r.fs.read(&finals[0]).unwrap().len(), bytes.len());
    w.shutdown().unwrap();
}

#[test]
fn the_local_scan_lists_no_unsealed_segment() {
    let (r, store_id, _) = unnamed_run_store("scan-open");
    let open: Vec<u64> =
        r.fs.read_dir(&r.dir.join(LOG_DIR))
            .unwrap()
            .into_iter()
            .filter_map(|e| SegmentName::parse(&e.name).filter(|n| !n.sealed))
            .map(|n| n.file_id)
            .collect();
    assert!(!open.is_empty());
    let files = scan(&r.fs, &r.dir, store_id).unwrap();
    assert!(files.iter().all(|f| !open.contains(&f.description.file_id)));
}

#[test]
fn the_rebuild_verifier_says_nothing_of_any_run() {
    assert_eq!(NoContext.verify(&[], &[]), Verdict::CannotSay);
}

/// Q-7300: the log's parser stops at the corrupt record; the scope of a later version after it is seen by the image
/// read, before a rebuild could leave the record out.
#[test]
fn an_undefined_scope_after_a_corrupt_record_is_unsupported_and_never_rebuilt() {
    let (r, store_id) = corrupt_store("scope-after-corrupt");
    let image = read_image(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    let (at, epoch) = image
        .records
        .last()
        .map(|p| (p.end, p.record.epoch + 1))
        .unwrap();
    let mut body = [epoch.to_le_bytes(), [0; 8], [0; 8]].concat();
    body.extend_from_slice(&[14, 0, 1, 0, 3, 0, 0, 0]);
    let mut later = Vec::new();
    kvik_log::block::encode_block(kvik_log::manifest::RECORD_LOST_RANGE, 0, &body, &mut later)
        .unwrap();
    r.fs.poke(&r.dir.join(MANIFEST), at as usize, &later);
    assert!(matches!(
        read_manifest(&manifest_bytes(&r.fs, &r.dir), &store_id),
        Err(kvik_log::manifest::ManifestError::Corrupt(_))
    ));
    let before = tree(&r.fs, &[r.dir.join("LOCK")]);
    match Writer::open(&r.config) {
        Err(OpenError::UnsupportedFormat { file, offset, .. }) => {
            assert_eq!((file, offset), (r.dir.join(MANIFEST), Some(at)));
        }
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("opened"),
    }
    assert_eq!(tree(&r.fs, &[r.dir.join("LOCK")]), before);
}
