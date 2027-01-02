//! Generated histories of seals, compacted-file publishes, merges, steps, sink faults, kills and manifest crashes
//! against a simple model: every object ever in the bucket is the sealed bytes its key names, and once the bucket
//! heals every live file is uploaded and verified once and every record but the last is uploaded, in order. A segment
//! whose local file is damaged or removed before its upload is owed until a compacted file holds it, and a damaged one
//! until a record names it, then given up.

mod upload_support;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kvik_backup::envelope::Envelope;
use kvik_backup::fake::{TestEnvelope, block_on};
use kvik_backup::keys::{Keys, ObjectName};
use kvik_backup::upload::{BackupDriver, Step, UploadError};
use kvik_files::catalogue::Tier;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::Body;
use kvik_log::fs::{Fs, OpenMode};
use kvik_sink_api::SinkError;
use proptest::prelude::*;
use upload_support::*;

#[derive(Clone, Debug)]
enum Kill {
    Restart,
    PowerLoss,
    Drop,
}

#[derive(Clone, Debug)]
enum Op {
    Publish(usize),
    Merge(usize),
    Seal(usize),
    Steps(usize),
    Fail(u64, SinkError),
    LoseReply(u64),
    Kill(Kill),
    CrashManifest(usize, Kill),
    /// Damages, or removes, the local file of a segment no copy record names, chosen by this number.
    Spoil(usize, bool),
    /// Records the finding of a damaged segment, chosen by this number.
    Find(usize),
}

/// The segments spoilt, each with whether its file is gone.
type Spoilt = BTreeMap<FileRef, bool>;

fn kill() -> impl Strategy<Value = Kill> {
    prop_oneof![Just(Kill::Restart), Just(Kill::PowerLoss), Just(Kill::Drop)]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (1usize..300).prop_map(Op::Seal),
        2 => (1usize..300).prop_map(Op::Publish),
        1 => (1usize..300).prop_map(Op::Merge),
        4 => (1usize..10).prop_map(Op::Steps),
        2 => (0u64..6, prop_oneof![
            Just(SinkError::Transient { reason: "t".into() }),
            Just(SinkError::Busy { queued: 1 }),
            Just(SinkError::HashMismatch { key: "k".into() }),
        ]).prop_map(|(o, e)| Op::Fail(o, e)),
        1 => (0u64..6).prop_map(Op::LoseReply),
        1 => kill().prop_map(Op::Kill),
        1 => (0usize..6, kill()).prop_map(|(n, k)| Op::CrashManifest(n, k)),
        1 => (any::<usize>(), any::<bool>()).prop_map(|(i, absent)| Op::Spoil(i, absent)),
        1 => any::<usize>().prop_map(Op::Find),
    ]
}

/// The model: what each key may hold. Any object in the bucket must be exactly this.
fn check_objects(h: &Harness) {
    let keys = Keys::new(ID);
    let env = TestEnvelope::new(KEY);
    let records = h.records();
    for (k, v) in h.sink.mem.objects() {
        let want = match keys.parse(&k) {
            Some(ObjectName::Store) => env.seal(&k, STORE_BYTES).unwrap(),
            Some(ObjectName::File { file, .. }) => {
                let (_, content) = h
                    .segments
                    .iter()
                    .find(|(d, _)| d.file_ref() == file)
                    .expect("an object for a file never sealed");
                env.seal(&k, content).unwrap()
            }
            Some(ObjectName::Record { epoch, .. }) => {
                let i = records
                    .iter()
                    .position(|r| r.epoch == epoch)
                    .expect("an object for a record not in the manifest");
                env.seal(&k, &uploaded_form(&records, i)).unwrap()
            }
            Some(ObjectName::Marker { .. }) => continue,
            other => panic!("unexpected object {k}: {other:?}"),
        };
        assert_eq!(v, want, "{k}");
    }
    check_markers(&h.sink.mem, false);
    assert_eq!(
        kvik_backup::plan::check_chain(&in_bucket(&h.sink.mem)),
        Ok(())
    );
    let log = lock(&h.sink.log);
    assert_eq!(log.violations, Vec::<String>::new());
}

fn merge(h: &mut Harness, len: usize, inputs: &[FileDescription]) {
    let file_id = h.segments.len() as u64 + 1;
    let content: Vec<u8> = (0..len)
        .map(|i| (i as u64 ^ file_id.wrapping_mul(263)) as u8)
        .collect();
    let first = inputs.iter().map(|d| d.range.unwrap().0).min().unwrap();
    let last = inputs.iter().map(|d| d.range.unwrap().1).max().unwrap();
    let d = FileDescription {
        kind: kind::COMPACTED,
        class: FileClass::Current,
        generation: 0,
        file_id,
        range: Some((first, last)),
        hash: sha256(&content),
        inputs: inputs.iter().map(|d| d.file_ref()).collect(),
    };
    let data = h.dir.join(kvik_files::name::DATA_DIR);
    let path = data.join(kvik_files::name::compacted(0, file_id));
    let f = h.fs.open(&path, OpenMode::CreateNew).unwrap();
    f.write_at(&content, 0).unwrap();
    f.sync_all().unwrap();
    drop(f);
    h.fs.sync_dir(&data).unwrap();
    h.segments.push((d.clone(), content));
    let n = last.1 - first.1 + 1;
    let layout = kvik_files::layout::CompactedLayout {
        file_id,
        level: 1,
        period_start: 0,
        period_len: 86_400_000_000_000,
        run_id: file_id,
        run_count: 1,
        min_t: 0,
        max_reach: 0,
        first_commit_time: 1,
        last_commit_time: 2,
        fact_count: n,
        positions: vec![(0, n)],
        has_entries: false,
        has_set_aside: false,
        complete: true,
        name_range: None,
    };
    lock(&h.app())
        .append(
            Body::Publish(kvik_files::record::Publish {
                left_out: Vec::new(),
                layouts: vec![layout],
                published: vec![d],
                retired: inputs.to_vec(),
            }),
            T0,
        )
        .unwrap();
    // The grace hour over: the retired inputs leave the device.
    for i in inputs {
        h.fs.remove_file(&data.join(kvik_files::name::compacted(0, i.file_id)))
            .unwrap();
    }
    h.fs.sync_dir(&data).unwrap();
}

fn restart(h: &Harness, k: &Kill) {
    match k {
        Kill::Restart => h.fs.restart(),
        Kill::PowerLoss => {
            h.fs.restart();
            h.fs.power_loss();
        }
        Kill::Drop => {}
    }
    h.reopen();
}

/// The live files with no copy record.
fn unverified(h: &Harness) -> BTreeSet<FileRef> {
    let snap = lock(&h.app()).catalogue().clone();
    let live = snap.live().filter(|e| !e.verified.contains(&Tier::Deep));
    live.map(|e| e.description.file_ref()).collect()
}

/// The segments of `spoilt` damaged and named by no finding.
fn unfound(h: &Harness, spoilt: &Spoilt) -> Vec<FileRef> {
    let app = h.app();
    let snap = lock(&app).catalogue().clone();
    let damaged = spoilt.iter().filter(|x| !x.1).map(|x| *x.0);
    damaged.filter(|f| snap.hot_finding(*f).is_none()).collect()
}

fn find(h: &Harness, f: FileRef) {
    let file = lock(&h.app())
        .catalogue()
        .file(f)
        .unwrap()
        .description
        .clone();
    let q = Quarantine {
        file,
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    lock(&h.app()).append(q.to_body(), T0).unwrap();
}

/// The segments of `spoilt` with no copy that may be given up, as a live compacted file holds them and those damaged
/// are recorded so, and the others.
fn owed(h: &Harness, spoilt: &Spoilt) -> (BTreeSet<FileRef>, BTreeSet<FileRef>) {
    let snap = lock(&h.app()).catalogue().clone();
    let unfound = unfound(h, spoilt);
    let held = |f: &FileRef| {
        if unfound.contains(f) {
            return false;
        }
        let (a, b) = snap.file(*f).unwrap().description.range.unwrap();
        snap.live().any(|e| {
            let (x, y) = e.description.range.unwrap();
            e.description.kind == kind::COMPACTED && x <= a && b <= y
        })
    };
    let owed = unverified(h);
    let spoilt = spoilt.keys().copied().filter(|f| owed.contains(f));
    spoilt.partition(held)
}

/// The file a failure of a local file names.
fn named(s: &Step) -> Option<FileRef> {
    match s {
        Step::Failed(UploadError::LocalHash { file } | UploadError::Unreadable { file, .. }) => {
            Some(*file)
        }
        _ => None,
    }
}

fn step(h: &Harness, d: &mut Driver, now: &mut Duration, spoilt: &Spoilt) {
    let (held, uncovered) = owed(h, spoilt);
    match block_on(d.step(*now)) {
        Step::Retry { after, .. } => *now += after,
        Step::Progress => {}
        Step::Idle => assert_eq!(uncovered, BTreeSet::new()),
        s => {
            let file = named(&s).unwrap_or_else(|| panic!("{s:?}"));
            assert!(uncovered.contains(&file), "{file:?} of {uncovered:?}");
        }
    }
    let owed = unverified(h).len() as u64;
    let queued = d.progress().queued_files;
    // One held elsewhere leaves the queue once it was tried.
    assert!(
        queued <= owed && owed <= queued + held.len() as u64,
        "{queued} {owed}"
    );
}

/// Publishes a compacted file over the first segment none covers yet; `false` when each is covered.
fn publish_next(h: &mut Harness, len: usize) -> bool {
    let snap = lock(&h.app()).catalogue().clone();
    let covered: Vec<_> = snap
        .files()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .flat_map(|e| e.description.inputs.clone())
        .collect();
    let next = h
        .segments
        .iter()
        .map(|(d, _)| d.clone())
        .find(|d| d.kind == kind::LOG_SEGMENT && !covered.contains(&d.file_ref()));
    if let Some(s) = &next {
        h.publish(len, s);
    }
    next.is_some()
}

fn play(ops: &[Op]) {
    let mut h = Harness::new();
    let mut d = h.driver();
    let mut now = Duration::ZERO;
    let mut spoilt = Spoilt::new();
    for op in ops {
        match op {
            Op::Seal(len) => {
                h.seal(*len);
            }
            Op::Publish(len) => {
                publish_next(&mut h, *len);
            }
            Op::Merge(len) => {
                let snap = lock(&h.app()).catalogue().clone();
                let mut live: Vec<FileDescription> = snap
                    .live()
                    .filter(|e| e.description.kind == kind::COMPACTED)
                    .map(|e| e.description.clone())
                    .collect();
                live.sort_by_key(|d| d.range.unwrap().0);
                // Rule 3: a merge's counts are its inputs', so only two files with no gap between them merge.
                let pair = live.windows(2).find(|p| {
                    let (a, b) = (p[0].range.unwrap().1, p[1].range.unwrap().0);
                    a.0 == b.0 && a.1 + 1 == b.1
                });
                if let Some(p) = pair {
                    let mut p = p.to_vec();
                    p.sort_by_key(|d| d.file_ref());
                    merge(&mut h, *len, &p);
                }
            }
            Op::Steps(n) => {
                for _ in 0..*n {
                    step(&h, &mut d, &mut now, &spoilt);
                }
            }
            Op::Spoil(i, absent) => {
                let owed = unverified(&h);
                let mut segments: Vec<FileDescription> = Vec::new();
                for (d, _) in &h.segments {
                    if d.kind == kind::LOG_SEGMENT && owed.contains(&d.file_ref()) {
                        segments.push(d.clone());
                    }
                }
                // One already `put` may still be reported by the bucket and recorded: its bytes went up whole. One
                // spoilt twice may first be reported as the last read found it.
                segments.retain(|d| {
                    let put = h.puts_of(&Keys::new(ID).file(d, 0)) > 0;
                    !put && !spoilt.contains_key(&d.file_ref())
                });
                if !segments.is_empty() {
                    let d = &segments[i % segments.len()];
                    h.put_local(d, (!absent).then_some(b"damaged"));
                    spoilt.insert(d.file_ref(), *absent);
                }
            }
            Op::Find(i) => {
                let of = unfound(&h, &spoilt);
                if !of.is_empty() {
                    find(&h, of[i % of.len()]);
                }
            }
            Op::Fail(at, e) => h.fault_at(h.ops() + at, Fault::Fail(e.clone())),
            Op::LoseReply(at) => h.fault_at(h.ops() + at, Fault::LoseReply),
            Op::Kill(k) => {
                drop(d);
                restart(&h, k);
                d = h.driver();
            }
            Op::CrashManifest(n, k) => {
                h.fs.crash_after(*n);
                for _ in 0..20 {
                    match block_on(d.step(now)) {
                        Step::Progress => {}
                        Step::Retry { after, .. } => now += after,
                        _ => break,
                    }
                }
                drop(d);
                h.fs.restart();
                restart(&h, k);
                d = h.driver();
            }
        }
        check_objects(&h);
    }
    h.heal();
    let (_, uncovered) = owed(&h, &spoilt);
    if !uncovered.is_empty() {
        let end = run(&mut d, &mut now, 10_000);
        assert!(
            named(&end).is_some_and(|f| uncovered.contains(&f)),
            "{end:?}"
        );
        assert_eq!(d.progress().queued_files, uncovered.len() as u64);
        assert!(unverified(&h).iter().all(|f| spoilt.contains_key(f)));
        check_objects(&h);
        unfound(&h, &spoilt).into_iter().for_each(|f| find(&h, f));
        while !owed(&h, &spoilt).1.is_empty() {
            assert!(publish_next(&mut h, 40));
        }
    }
    run_idle(&mut d, &mut now);
    check_objects(&h);
    h.check_done_but(&owed(&h, &spoilt).0);
    let p = d.progress();
    assert_eq!(p.queued_files, 0);
    assert_eq!(p.queued_records, 1);
    let last = h
        .segments
        .iter()
        .rfind(|(d, _)| d.kind == kind::LOG_SEGMENT)
        .and_then(|(d, _)| d.range)
        .map(|r| r.1);
    assert_eq!(p.backed_up_through, last);
}

proptest! {
    #[test]
    fn every_history_ends_with_each_file_uploaded_once_and_every_record_in_order(
        ops in proptest::collection::vec(op(), 0..40)
    ) {
        play(&ops);
    }
}

#[test]
fn a_merge_of_two_live_files_with_one_between_them_is_skipped_by_the_generator() {
    use Op::*;
    play(&[
        Seal(1),
        Seal(1),
        Seal(1),
        Publish(1),
        Seal(1),
        Seal(1),
        Publish(1),
        Publish(1),
        Publish(1),
        Merge(1),
        Publish(1),
        Merge(1),
        Merge(1),
    ]);
}
