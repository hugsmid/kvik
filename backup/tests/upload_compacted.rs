//! Compacted files (kind 2) in the upload driver: uploaded from `data/`, after log segments, with the publish record
//! waiting for them, and one too large for an object reported by name (backup-81d 3.6).

mod upload_support;

use std::time::Duration;

use kvik_backup::fake::TestEnvelope;
use kvik_backup::keys::Keys;
use kvik_backup::plan::{PlanInput, PlanMode, plan};
use kvik_backup::upload::{Step, UploadError, Uploader};
use kvik_files::catalogue::Catalogue;
use kvik_files::desc::kind;
use kvik_files::record::Body;
use proptest::prelude::*;
use upload_support::*;

fn first_put(h: &Harness, key: &str) -> Option<usize> {
    h.events()
        .iter()
        .position(|e| matches!(e, Event::Put(k) if k == key))
}

fn publish_epoch(h: &Harness) -> u64 {
    h.records()
        .iter()
        .find(|r| matches!(r.body, Body::Publish(_)))
        .unwrap()
        .epoch
}

#[test]
fn a_compacted_file_uploads_from_data_and_its_publish_record_follows() {
    let mut h = Harness::new();
    let s = h.seal(10);
    let c = h.publish(300, &s);
    h.seal(10);
    run_idle(&mut h.driver(), &mut Duration::default());
    let keys = Keys::new(ID);
    assert_eq!(h.puts_of(&keys.file(&c, 0)), 1);
    let file = first_put(&h, &keys.file(&c, 0)).unwrap();
    let record = first_put(&h, &keys.record(0, publish_epoch(&h))).unwrap();
    assert!(file < record, "{file} {record}");
    h.check_done();
}

#[test]
fn log_segments_go_up_before_compacted_files_whatever_their_positions() {
    let mut h = Harness::new();
    let s1 = h.seal(10);
    let c = h.publish(30, &s1);
    let s2 = h.seal(10);
    let s3 = h.seal(10);
    run_idle(&mut h.driver(), &mut Duration::default());
    let keys = Keys::new(ID);
    let at = |d| first_put(&h, &keys.file(d, 0)).unwrap();
    assert!(
        at(&s1) < at(&s2) && at(&s2) < at(&s3),
        "segments by position"
    );
    assert!(
        at(&s3) < at(&c),
        "a compacted file below a later segment went first"
    );
    h.check_done();
}

#[test]
fn a_compacted_file_above_max_object_fails_naming_it_and_holds_its_publish_record() {
    let mut h = Harness::new();
    let s = h.seal(10);
    let c = h.publish(5_000, &s);
    h.seal(10);
    let mut cfg = cfg();
    cfg.max_object = 4_000;
    let mut d = Uploader::new(
        h.sink.clone(),
        TestEnvelope::new(KEY),
        Keys::new(ID),
        h.local(),
        h.port(),
        cfg,
    );
    match run(&mut d, &mut Duration::default(), 100) {
        Step::Failed(UploadError::TooLarge { file, size }) => {
            assert_eq!(file, c.file_ref());
            assert!(size > 4_000, "{size}");
        }
        s => panic!("{s:?}"),
    }
    let keys = Keys::new(ID);
    assert_eq!(h.puts_of(&keys.file(&c, 0)), 0);
    assert_eq!(h.puts_of(&keys.file(&s, 0)), 1);
    assert_eq!(h.puts_of(&keys.record(0, publish_epoch(&h))), 0);
}

/// A plaintext at the limit passes the read; its sealed object, above it, still fails naming the file.
#[test]
fn a_sealed_object_above_max_object_fails_naming_its_file() {
    let mut h = Harness::new();
    let s = h.seal(10);
    let c = h.publish(4_000, &s);
    let mut cfg = cfg();
    cfg.max_object = 4_000;
    let mut d = Uploader::new(
        h.sink.clone(),
        TestEnvelope::new(KEY),
        Keys::new(ID),
        h.local(),
        h.port(),
        cfg,
    );
    match run(&mut d, &mut Duration::default(), 100) {
        Step::Failed(UploadError::TooLarge { file, size }) => {
            assert_eq!(file, c.file_ref());
            assert!(size > 4_000, "{size}");
        }
        s => panic!("{s:?}"),
    }
}

/// The bucket an idle upload leaves, against the restore planner: the plan passes, lists log segments only, each
/// with its object in the bucket, and every compacted object's positions lie in planned segments (Q-11443).
/// The first `compacted` segments each get a compacted file, in order (the catalogue compacts in position order).
fn plan_covers_every_compacted_object(segments: usize, compacted: usize) {
    let mut h = Harness::new();
    let mut kind2 = Vec::new();
    for i in 0..segments {
        let s = h.seal(10 + i);
        if i < compacted {
            kind2.push(h.publish(40 + i, &s));
        }
    }
    h.seal(5);
    run_idle(&mut h.driver(), &mut Duration::default());
    let mut c = Catalogue::new();
    for u in in_bucket(&h.sink.mem) {
        c.apply(&u.record).unwrap();
    }
    let p = plan(&PlanInput {
        generation: 1,
        nonce: 1,
        source_generation: 0,
        source: &c,
        mode: PlanMode::Full,
        recovery_after: &[],
        reported: &std::collections::BTreeMap::new(),
    })
    .unwrap();
    let keys = Keys::new(ID);
    let objects = h.sink.mem.objects();
    assert!(
        p.record
            .files
            .iter()
            .all(|f| f.description.kind == kind::LOG_SEGMENT
                && objects.contains_key(&keys.file(&f.description, 0)))
    );
    for k in &kind2 {
        assert!(objects.contains_key(&keys.file(k, 0)), "{k:?} not uploaded");
        let (first, last) = k.range.unwrap();
        for q in first.1..=last.1 {
            assert!(
                p.record.files.iter().any(|f| {
                    let (a, b) = f.description.range.unwrap();
                    a <= (0, q) && (0, q) <= b
                }),
                "position {q} of {k:?} in no planned segment"
            );
        }
    }
}

#[test]
fn the_planner_restores_every_compacted_objects_positions_from_log_segments() {
    plan_covers_every_compacted_object(3, 2);
}

proptest::proptest! {
    #[test]
    fn for_any_history_the_planner_restores_compacted_positions_from_log_segments(
        (segments, compacted) in (1usize..7).prop_flat_map(|n| (Just(n), 0..=n)),
    ) {
        plan_covers_every_compacted_object(segments, compacted);
    }
}
