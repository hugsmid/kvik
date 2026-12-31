//! Guards of the restore executor: a drill never writes, a plan of the other mode, claim retries, lagging listings,
//! the bucket probe and the records read past a rebuilt manifest not yet whole (`spec.md` §8 Generations, Restore, Restore drill).

mod support;

use std::path::Path;
use std::sync::Arc;

use kvik_backup::envelope::Envelope;
use kvik_backup::fake::{MemSink, TestEnvelope, block_on};
use kvik_backup::keys::{Keys, ObjectName};
use kvik_backup::plan::{PlanError, PlanInput, PlanMode, RestorePlan};
use kvik_backup::restore::{Prepared, RestoreDriver, RestoreError, Restorer};
use kvik_backup::upload::Refused;
use kvik_files::record::{Body, Rebuild, Record, RecordError, record_type};
use kvik_log::Element;
use kvik_log::block::encode_block;
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::mark::{MarkSlot, encode_mark_file};
use kvik_log::name::SegmentName;
use kvik_log::store::{LOG_DIR, MARK};
use kvik_sink::fake::{Checksums, FakeBucket};
use kvik_sink_api::SinkError;
use support::*;

#[test]
fn a_drill_over_a_full_restore_whose_record_upload_failed_is_refused_and_puts_nothing() {
    let mut src = source(ID, 2, false);
    let sink = Arc::new(FaultSink::new(mem_with(&bucket(&mut src))));
    let record = Keys::new(ID).record(1, 1);
    sink.set(&record, Some(Fault::Delay(u32::MAX)));
    let fs = MemFs::new();
    let full = block_on(restorer(sink.clone(), &fs, PlanMode::Full, KEY).prepare(1));
    assert!(matches!(full, Err(RestoreError::Sink(_))), "{full:?}");
    sink.set(&record, None);
    let objects = sink.inner.objects();
    let before = sink.log().len();
    let drill = block_on(restorer(sink.clone(), &fs, PlanMode::Drill, KEY).prepare(2));
    assert!(sink.log()[before..].iter().all(|(op, _)| *op != "put"));
    assert_eq!(sink.inner.objects(), objects);
    assert!(!objects.contains_key(&record));
    assert!(matches!(drill, Err(RestoreError::Io(_))), "{drill:?}");
}

#[test]
fn a_claim_rejected_with_nothing_stored_retries_the_same_generation() {
    let mut src = source(ID, 2, false);
    let sink = Arc::new(FaultSink::new(mem_with(&bucket(&mut src))));
    let claim = Keys::new(ID).claim(1);
    sink.set(&claim, Some(Fault::RejectPut(2)));
    let fs = MemFs::new();
    let (p, _) = restore(&mut restorer(sink.clone(), &fs, PlanMode::Full, KEY)).unwrap();
    assert_eq!(p.record.generation, 1);
    assert_eq!(sink.count("put", &claim), 3);
    let mine = claim_in(&sink.inner.objects(), ID, KEY, 1);
    assert_eq!(mine.nonce, p.record.stamp.nonce);
    assert_eq!(claims(&sink.inner.objects(), ID), [claim]);
}

#[test]
fn a_claim_rejected_after_a_marker_was_stored_takes_the_next_generation() {
    let mut src = source(ID, 2, false);
    let sink = Arc::new(FaultSink::new(mem_with(&bucket(&mut src))));
    let keys = Keys::new(ID);
    sink.set(&keys.claim(1), Some(Fault::StoreThenMismatch));
    let fs = MemFs::new();
    let (p, _) = restore(&mut restorer(sink.clone(), &fs, PlanMode::Full, KEY)).unwrap();
    assert_eq!((p.record.generation, p.record.source_generation), (2, 0));
    assert_eq!(sink.count("put", &keys.claim(1)), 1);
}

#[test]
fn the_three_claim_tries_count_per_generation() {
    let mut src = source(ID, 2, false);
    let sink = Arc::new(FaultSink::new(mem_with(&bucket(&mut src))));
    let keys = Keys::new(ID);
    sink.set(&keys.claim(1), Some(Fault::StoreThenMismatch));
    sink.set(&keys.claim(2), Some(Fault::RejectPut(2)));
    let fs = MemFs::new();
    let (p, _) = restore(&mut restorer(sink.clone(), &fs, PlanMode::Full, KEY)).unwrap();
    assert_eq!(p.record.generation, 2);
    assert_eq!(sink.count("put", &keys.claim(2)), 3);
}

#[test]
fn a_claim_rejected_three_times_with_nothing_stored_fails_and_skips_no_generation() {
    let mut src = source(ID, 2, false);
    let sink = Arc::new(FaultSink::new(mem_with(&bucket(&mut src))));
    let claim = Keys::new(ID).claim(1);
    sink.set(&claim, Some(Fault::RejectPut(10)));
    let fs = MemFs::new();
    let r = block_on(restorer(sink.clone(), &fs, PlanMode::Full, KEY).prepare(1));
    assert!(
        matches!(r, Err(RestoreError::Sink(SinkError::HashMismatch { .. }))),
        "{r:?}"
    );
    assert_eq!(sink.count("put", &claim), 3);
    assert!(claims(&sink.inner.objects(), ID).is_empty());
}

#[test]
fn a_generation_whose_records_list_empty_while_its_restore_record_is_stored_is_refused_not_skipped()
{
    let mut src = source(ID, 2, false);
    let bucket = fake_bucket(&mut src);
    bucket.set_list_lag(1_000);
    let first = MemFs::new();
    let (p, _) = restore(&mut restorer(bucket.sink(), &first, PlanMode::Full, KEY)).unwrap();
    assert_eq!(p.record.generation, 1);
    let record = Keys::new(ID).record(1, 1);
    assert!(bucket.object(&record).is_some());
    for mode in [PlanMode::Drill, PlanMode::Full] {
        let fs = MemFs::new();
        let r = block_on(restorer(bucket.sink(), &fs, mode.clone(), KEY).prepare(1));
        assert!(
            matches!(r, Err(RestoreError::ListingIncomplete { generation: 1 })),
            "{mode:?}: {r:?}"
        );
        assert!(fs.paths().is_empty(), "{mode:?}");
    }
}

fn fake_bucket(src: &mut Source) -> FakeBucket {
    let bucket = FakeBucket::new();
    upload(&bucket.sink(), src);
    use_copies(src);
    bucket
}

fn refused(r: Result<Prepared, RestoreError>) -> Option<Refused> {
    match r {
        Err(RestoreError::Refused(x)) => Some(x),
        _ => None,
    }
}

#[test]
fn a_bucket_without_conditional_writes_is_refused_before_the_claim() {
    let mut src = source(ID, 2, false);
    let objects = bucket(&mut src);
    let keys = Keys::new(ID);
    for earlier in [false, true] {
        for fault in [Fault::Overwrite, Fault::OverwriteQuietly, Fault::Pretend] {
            let sink = Arc::new(FaultSink::new(mem_with(&objects)));
            if earlier {
                sink.inner.set(&keys.probe(), b"an earlier probe");
            }
            sink.set(&keys.probe(), Some(fault));
            let fs = MemFs::new();
            let r = block_on(restorer(sink.clone(), &fs, PlanMode::Full, KEY).prepare(1));
            let ctx = format!("earlier {earlier}, {fault:?}: {r:?}");
            assert_eq!(refused(r), Some(Refused::NoConditionalWrites), "{ctx}");
            assert!(claims(&sink.inner.objects(), ID).is_empty(), "{ctx}");
            assert!(fs.paths().is_empty(), "{ctx}");
        }
    }
}

#[test]
fn a_bucket_without_checksum_checks_is_refused_before_the_claim_and_a_drill_does_not_probe() {
    let mut src = source(ID, 2, false);
    let objects = bucket(&mut src);
    let keys = Keys::new(ID);
    for hashes in [Hashes::Trusted, Hashes::StoreRejected, Hashes::Swallowed] {
        let sink = Arc::new(FaultSink::new(mem_with(&objects)));
        sink.set_hashes(hashes);
        let fs = MemFs::new();
        let r = block_on(restorer(sink.clone(), &fs, PlanMode::Full, KEY).prepare(1));
        assert_eq!(refused(r), Some(Refused::NoChecksums), "{hashes:?}");
        if matches!(hashes, Hashes::Trusted) {
            let probes: Vec<Vec<u8>> = sink
                .inner
                .objects()
                .into_iter()
                .filter(|(k, _)| matches!(keys.parse(k), Some(ObjectName::ChecksumProbe(_))))
                .map(|(_, v)| v)
                .collect();
            assert_eq!(probes, [b"kvik checksum probe".to_vec()]);
        }
        assert!(claims(&sink.inner.objects(), ID).is_empty());
        assert!(fs.paths().is_empty());
        let before = sink.log().len();
        restore(&mut restorer(
            sink.clone(),
            &MemFs::new(),
            PlanMode::Drill,
            KEY,
        ))
        .unwrap();
        assert!(sink.log()[before..].iter().all(|(op, _)| *op != "put"));
    }
}

#[test]
fn a_probe_whose_checksum_is_not_reported_refuses_the_bucket_before_the_claim() {
    let mut src = source(ID, 2, false);
    let objects = bucket(&mut src);
    let probe = Keys::new(ID).probe();
    for earlier in [false, true] {
        let sink = Arc::new(FaultSink::new(mem_with(&objects)));
        if earlier {
            sink.inner.set(&probe, b"an earlier probe");
        }
        sink.set(&probe, Some(Fault::Unreported));
        let fs = MemFs::new();
        let r = block_on(restorer(sink.clone(), &fs, PlanMode::Full, KEY).prepare(1));
        assert_eq!(refused(r), Some(Refused::NoChecksums), "{earlier}");
        assert!(claims(&sink.inner.objects(), ID).is_empty(), "{earlier}");
        assert!(fs.paths().is_empty(), "{earlier}");
    }
}

/// The S3 sink cannot fetch `STORE` whole from such a bucket, which comes before the probe.
#[test]
fn a_full_restore_from_a_bucket_that_reports_no_checksum_is_refused_and_writes_nothing() {
    let mut src = source(ID, 2, false);
    let bucket = fake_bucket(&mut src);
    let before = bucket.keys();
    bucket.set_checksums(Checksums::NotReported);
    let fs = MemFs::new();
    let r = block_on(restorer(Arc::new(bucket.sink()), &fs, PlanMode::Full, KEY).prepare(1));
    assert_eq!(refused(r), Some(Refused::NoChecksums));
    assert_eq!(bucket.keys(), before);
    assert!(fs.paths().is_empty());
    let r = block_on(restorer(Arc::new(bucket.sink()), &fs, PlanMode::Drill, KEY).prepare(1));
    assert!(
        matches!(
            &r,
            Err(RestoreError::Sink(SinkError::ChecksumMissing { .. }))
        ),
        "a drill refuses no bucket: {r:?}"
    );
}

#[test]
fn a_bucket_that_passed_keeps_its_probe_unchanged_and_passes_again() {
    let mut src = source(ID, 2, false);
    let sink = Arc::new(mem_with(&bucket(&mut src)));
    let keys = Keys::new(ID);
    restore(&mut restorer(
        sink.clone(),
        &MemFs::new(),
        PlanMode::Full,
        KEY,
    ))
    .unwrap();
    let kept = sink.objects()[&keys.probe()].clone();
    sink.remove(&keys.claim(1));
    sink.remove(&keys.record(1, 1));
    let (p, _) = restore(&mut restorer(
        sink.clone(),
        &MemFs::new(),
        PlanMode::Full,
        KEY,
    ))
    .unwrap();
    assert_eq!(p.record.generation, 1);
    assert_eq!(sink.objects()[&keys.probe()], kept);
    let prefix = format!("{}/", keys.probe());
    assert!(!sink.objects().keys().any(|k| k.starts_with(&prefix)));
}

#[test]
fn a_sink_fault_during_the_probe_is_a_sink_error_not_a_refusal() {
    let mut src = source(ID, 2, false);
    let objects = bucket(&mut src);
    for fault in [Fault::Delay(1), Fault::RejectPut(1)] {
        let sink = Arc::new(FaultSink::new(mem_with(&objects)));
        sink.set(&Keys::new(ID).probe(), Some(fault));
        let r = block_on(restorer(sink.clone(), &MemFs::new(), PlanMode::Full, KEY).prepare(1));
        assert!(matches!(r, Err(RestoreError::Sink(_))), "{fault:?}: {r:?}");
    }
}

#[test]
fn q108_a_rebuilt_manifest_not_yet_whole_in_the_bucket_is_not_read() {
    let mut src = source(ID, 3, false);
    let sink = MemSink::new();
    upload(&sink, &mut src);
    use_copies(&src);
    let mut carried = Record::new(7, 0, 12, Body::Sealed(vec![src.segments[0].0.clone()]));
    carried.old_epoch = Some(2);
    for (previous, r) in [
        (0, Record::new(5, 0, 12, Body::Rebuild(Rebuild::default()))),
        (
            5,
            Record {
                old_epoch: Some(1),
                ..Record::new(6, 0, 12, Body::Empty)
            },
        ),
        (6, carried),
    ] {
        put_record(&sink, ID, previous, &r);
    }
    let fs = MemFs::new();
    let (p, o) = restore(&mut restorer(sink, &fs, PlanMode::Drill, KEY)).unwrap();
    let listed: Vec<_> = p
        .record
        .files
        .iter()
        .map(|f| f.description.clone())
        .collect();
    let all: Vec<_> = src.segments.iter().map(|(d, _)| d.clone()).collect();
    assert_eq!(listed, all);
    assert_eq!(o.installed.len(), 3);
}

fn other_mode_plan(input: &PlanInput<'_>) -> Result<RestorePlan, PlanError> {
    let mut p = hand_plan(input)?;
    p.record.drill = !p.record.drill;
    Ok(p)
}

#[test]
fn a_plan_whose_record_has_the_other_mode_is_refused_before_the_record_is_written() {
    for mode in [PlanMode::Full, PlanMode::Drill] {
        let mut src = source(ID, 2, false);
        let sink = Arc::new(mem_with(&bucket(&mut src)));
        let fs = MemFs::new();
        let mut r = Restorer::new(
            sink.clone(),
            Box::new(|_| TestEnvelope::new(KEY)),
            local(&fs),
            other_mode_plan,
            Box::new({
                let mut n = 76;
                move || {
                    n += 1;
                    n
                }
            }),
            cfg(mode.clone()),
        );
        let got = block_on(r.prepare(1));
        assert!(
            matches!(got, Err(RestoreError::Plan(PlanError::Invalid(_)))),
            "{mode:?}: {got:?}"
        );
        let keys = Keys::new(ID);
        assert!(
            !sink
                .objects()
                .keys()
                .any(|k| matches!(keys.parse(k), Some(ObjectName::Record { generation, .. }) if generation > 0)),
            "{mode:?}"
        );
        assert!(fs.paths().is_empty(), "{mode:?}");
    }
}

#[test]
fn a_full_restore_retried_after_a_failure_past_its_claim_keeps_its_generation() {
    let mut src = source(ID, 2, false);
    let sink = Arc::new(FaultSink::new(mem_with(&bucket(&mut src))));
    let keys = Keys::new(ID);
    sink.set(&keys.record(0, 1), Some(Fault::Delay(1)));
    let fs = MemFs::new();
    let mut r = restorer(sink.clone(), &fs, PlanMode::Full, KEY);
    let first = block_on(r.prepare(1));
    assert!(matches!(first, Err(RestoreError::Sink(_))), "{first:?}");
    assert_eq!(claims(&sink.inner.objects(), ID), [keys.claim(1)]);
    let (p, _) = restore(&mut r).unwrap();
    assert_eq!(p.record.generation, 1);
    assert_eq!(claims(&sink.inner.objects(), ID), [keys.claim(1)]);
    let mine = claim_in(&sink.inner.objects(), ID, KEY, 1);
    assert_eq!(mine.nonce, p.record.stamp.nonce);
}

#[test]
fn a_retry_past_its_claim_after_a_higher_claim_is_superseded_and_claims_nothing_more() {
    let mut src = source(ID, 2, false);
    let sink = Arc::new(FaultSink::new(mem_with(&bucket(&mut src))));
    let keys = Keys::new(ID);
    sink.set(&keys.record(0, 1), Some(Fault::Delay(1)));
    let fs = MemFs::new();
    let mut r = restorer(sink.clone(), &fs, PlanMode::Full, KEY);
    assert!(block_on(r.prepare(1)).is_err());
    let other = sealed_claim(ID, KEY, 2, 99);
    sink.inner.set(&keys.claim(2), &other);
    let again = block_on(r.prepare(1));
    assert!(
        matches!(again, Err(RestoreError::Superseded { by: 2 })),
        "{again:?}"
    );
    assert_eq!(
        claims(&sink.inner.objects(), ID),
        [keys.claim(1), keys.claim(2)]
    );
    assert!(fs.paths().is_empty());
}

/// A bucket with one full restore, into generation 1.
fn restored_once() -> Arc<FaultSink> {
    let mut src = source(ID, 2, false);
    let sink = Arc::new(FaultSink::new(mem_with(&bucket(&mut src))));
    let fs = MemFs::new();
    let (p, _) = restore(&mut restorer(sink.clone(), &fs, PlanMode::Full, KEY)).unwrap();
    assert_eq!(p.record.generation, 1);
    sink
}

/// A bucket with two full restores: generations 1 and 2 each begin with a restore record.
fn restored_twice() -> Arc<FaultSink> {
    let sink = restored_once();
    let fs = MemFs::new();
    let (p, _) = restore(&mut restorer(sink.clone(), &fs, PlanMode::Full, KEY)).unwrap();
    assert_eq!((p.record.generation, p.record.source_generation), (2, 1));
    sink
}

/// Gives the restore record that opens `generation` a field reserved for a later version (`format.md` A.14 `0x25`).
fn later_restore_record(sink: &FaultSink, generation: u32) {
    let key = Keys::new(ID).record(generation, 1);
    let env = TestEnvelope::new(KEY);
    let plain = env.open(&key, &sink.inner.objects()[&key]).unwrap();
    let (previous, block) = plain.split_at(8);
    let len = u32::from_le_bytes(block[4..8].try_into().unwrap()) as usize;
    let mut body = block[16..16 + len].to_vec();
    body.resize(len.next_multiple_of(4), 0);
    body.extend_from_slice(&[17, 0, 4, 0, 1, 0, 0, 0]);
    let mut out = previous.to_vec();
    encode_block(block[0], 0, &body, &mut out).unwrap();
    sink.inner.set(&key, &env.seal(&key, &out).unwrap());
}

fn assert_later_refused(sink: &Arc<FaultSink>, generation: u32, claimed: &[String]) {
    let keys = Keys::new(ID);
    for mode in [PlanMode::Full, PlanMode::Drill] {
        let before = sink.log().len();
        let fs = MemFs::new();
        let r = block_on(restorer(sink.clone(), &fs, mode.clone(), KEY).prepare(1));
        match r {
            Err(RestoreError::Record { key, source }) => {
                assert_eq!(key, keys.record(generation, 1), "{mode:?}");
                let refused = Element::Field {
                    entry_type: record_type::RESTORE,
                    field: 17,
                };
                assert_eq!(source, RecordError::Unsupported(refused), "{mode:?}");
            }
            other => panic!("{mode:?}: {other:?}"),
        }
        let log = sink.log();
        let mut puts = log[before..].iter().filter(|(op, _)| *op == "put");
        match mode {
            PlanMode::Drill => assert_eq!(puts.next(), None),
            _ => assert!(puts.all(|(_, k)| matches!(
                keys.parse(k),
                Some(ObjectName::Probe | ObjectName::ChecksumProbe(_))
            ))),
        }
        assert_eq!(claims(&sink.inner.objects(), ID), claimed, "{mode:?}");
        assert!(fs.paths().is_empty(), "{mode:?}");
    }
}

/// Q-13541.
#[test]
fn a_restore_record_a_later_version_wrote_in_the_newest_generation_is_refused_before_a_claim() {
    let sink = restored_once();
    later_restore_record(&sink, 1);
    assert_later_refused(&sink, 1, &[Keys::new(ID).claim(1)]);
}

#[test]
fn a_restore_record_a_later_version_wrote_in_generation_2_over_a_whole_generation_1_is_refused_before_a_claim()
 {
    let sink = restored_twice();
    later_restore_record(&sink, 2);
    let keys = Keys::new(ID);
    assert_later_refused(&sink, 2, &[keys.claim(1), keys.claim(2)]);
}

#[test]
fn a_restore_record_a_later_version_wrote_below_the_generation_read_does_not_refuse_a_restore() {
    let sink = restored_twice();
    later_restore_record(&sink, 1);
    let fs = MemFs::new();
    let (p, _) = restore(&mut restorer(sink, &fs, PlanMode::Full, KEY)).unwrap();
    assert_eq!((p.record.generation, p.record.source_generation), (3, 2));
}

/// Q-13541: only a version refusal comes before the claim; the read after it judges the rest (Q-615).
#[test]
fn a_restore_record_that_does_not_open_or_decode_fails_the_restore_after_its_claim() {
    let keys = Keys::new(ID);
    let key = keys.record(1, 1);
    let sealed_invalid = TestEnvelope::new(KEY).seal(&key, &[0; 24]).unwrap();
    for (bytes, opens) in [(sealed_invalid, true), (vec![0; 24], false)] {
        let sink = restored_once();
        sink.inner.set(&key, &bytes);
        let fs = MemFs::new();
        let r = block_on(restorer(sink.clone(), &fs, PlanMode::Full, KEY).prepare(1));
        match r {
            Err(RestoreError::Record {
                key: k,
                source: RecordError::Invalid(_),
            }) if opens => assert_eq!(k, key),
            Err(RestoreError::Envelope { key: k, .. }) if !opens => assert_eq!(k, key),
            other => panic!("opens {opens}: {other:?}"),
        }
        assert_eq!(
            claims(&sink.inner.objects(), ID),
            [keys.claim(1), keys.claim(2)],
            "opens {opens}"
        );
        assert!(fs.paths().is_empty(), "opens {opens}");
    }
}

/// A restore that stopped after its claim leaves a generation with no record; the one below is the source.
#[test]
fn a_restore_record_a_later_version_wrote_below_a_claimed_generation_without_records_is_refused_before_a_claim()
 {
    let sink = restored_once();
    later_restore_record(&sink, 1);
    let keys = Keys::new(ID);
    sink.inner
        .set(&keys.claim(2), &sealed_claim(ID, KEY, 2, 99));
    assert_later_refused(&sink, 1, &[keys.claim(1), keys.claim(2)]);
}

#[test]
fn a_restore_record_that_cannot_be_read_before_the_claim_leaves_the_bucket_unclaimed_and_a_retry_restores()
 {
    let sink = restored_once();
    let keys = Keys::new(ID);
    sink.set(&keys.record(1, 1), Some(Fault::Delay(1)));
    let fs = MemFs::new();
    let mut r = restorer(sink.clone(), &fs, PlanMode::Full, KEY);
    let first = block_on(r.prepare(1));
    assert!(matches!(first, Err(RestoreError::Sink(_))), "{first:?}");
    assert_eq!(claims(&sink.inner.objects(), ID), [keys.claim(1)]);
    assert!(fs.paths().is_empty());
    let (p, _) = restore(&mut r).unwrap();
    assert_eq!((p.record.generation, p.record.source_generation), (2, 1));
    assert_eq!(
        claims(&sink.inner.objects(), ID),
        [keys.claim(1), keys.claim(2)]
    );
}

/// The mark `init_generation` writes for `p`.
fn first_mark(p: &Prepared) -> MarkSlot {
    let start = p.record.generation_start();
    MarkSlot {
        generation: start.generation,
        store_id: p.store_id,
        boot_id: [0; 16],
        counter: 1,
        file_id: 0,
        offset: 0,
        last_sequence: start.stamp.sequence - 1,
        max_series_id: 0,
        stamp: start.stamp,
    }
}

fn write_log(fs: &MemFs, name: &str, bytes: &[u8]) {
    let path = Path::new(DIR).join(LOG_DIR).join(name);
    let f = fs.open(&path, OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_all().unwrap();
}

/// A finished restore, and the bucket it read.
fn finished(mode: PlanMode) -> (MemFs, Arc<FaultSink>, Prepared) {
    let sink = Arc::new(FaultSink::new(mem_with(&bucket(&mut source(ID, 2, false)))));
    let fs = MemFs::new();
    let (p, _) = restore(&mut restorer(sink.clone(), &fs, mode, KEY)).unwrap();
    (fs, sink, p)
}

#[test]
fn a_restore_over_a_restored_store_whose_writer_has_run_is_refused_with_no_request() {
    let segment = |sealed| {
        move |p: &Prepared| {
            let name = SegmentName {
                generation: p.record.generation,
                file_id: 9,
                sealed,
            };
            (name.to_string(), Vec::new())
        }
    };
    let mark = |f: fn(&mut MarkSlot)| {
        move |p: &Prepared| {
            let mut m = first_mark(p);
            f(&mut m);
            (MARK.to_owned(), encode_mark_file([Some(m), None]).to_vec())
        }
    };
    type Left = Box<dyn Fn(&Prepared) -> (String, Vec<u8>)>;
    let rows: [(&str, Left); 5] = [
        ("an open segment", Box::new(segment(false))),
        ("a sealed segment", Box::new(segment(true))),
        ("an advanced mark", Box::new(mark(|m| m.last_sequence += 1))),
        (
            "a mark with a boot id",
            Box::new(mark(|m| m.boot_id[0] = 1)),
        ),
        ("a later generation", Box::new(mark(|m| m.generation += 1))),
    ];
    for (what, left) in rows {
        let (fs, sink, p) = finished(PlanMode::Full);
        let (name, bytes) = left(&p);
        write_log(&fs, &name, &bytes);
        // Before the store id, the mode and the key are judged.
        for (mode, key) in [
            (PlanMode::Full, KEY),
            (PlanMode::Full, [0; 32]),
            (PlanMode::Drill, KEY),
        ] {
            let (requests, paths) = (sink.log().len(), fs.paths());
            let r = block_on(restorer(sink.clone(), &fs, mode, key).prepare(2));
            assert!(
                matches!(r, Err(RestoreError::InService { generation }) if generation == p.record.generation),
                "{what}: {r:?}"
            );
            assert_eq!(sink.log().len(), requests, "{what}");
            assert_eq!(fs.paths(), paths, "{what}");
        }
    }
}

/// A drill's store takes no writes, so nothing in its directory says that a writer has run.
#[test]
fn a_drill_is_resumed_whatever_mark_its_directory_holds() {
    let (fs, sink, p) = finished(PlanMode::Drill);
    let mut m = first_mark(&p);
    m.last_sequence += 1;
    write_log(&fs, MARK, &encode_mark_file([Some(m), None]));
    let again = block_on(restorer(sink, &fs, PlanMode::Drill, KEY).prepare(2)).unwrap();
    assert!(again.resumed);
}

#[test]
fn a_finished_restore_not_yet_opened_is_resumed_again() {
    for marked in [false, true] {
        let (fs, sink, p) = finished(PlanMode::Full);
        if marked {
            write_log(&fs, MARK, &encode_mark_file([Some(first_mark(&p)), None]));
        }
        let (again, o) = restore(&mut restorer(sink, &fs, PlanMode::Full, KEY)).unwrap();
        assert!(again.resumed && again.record == p.record, "{marked}");
        assert!(o.installed.is_empty(), "{marked}: {o:?}");
    }
}

#[test]
fn a_torn_mark_alone_does_not_say_the_writer_has_run() {
    let (fs, sink, p) = finished(PlanMode::Full);
    let mut m = first_mark(&p);
    m.last_sequence += 1;
    let mut image = encode_mark_file([Some(m), None]);
    image[20] ^= 0xff;
    write_log(&fs, MARK, &image);
    let again = block_on(restorer(sink, &fs, PlanMode::Full, KEY).prepare(2)).unwrap();
    assert!(again.resumed);
}
