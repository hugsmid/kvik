//! A restore of a store whose log segment was rebuilt in place (self-repair A2.11, IG-16, rule W, P-7, P-8): from
//! every prefix of its records it fetches the key those records give, never an object of another restatement.

mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use kvik_backup::envelope::Envelope;
use kvik_backup::fake::{MemSink, TestEnvelope};
use kvik_backup::keys::Keys;
use kvik_backup::marker::Summary;
use kvik_backup::plan::{PlanMode, plan};
use kvik_backup::restore::Restorer;
use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::desc::FileDescription;
use kvik_files::record::{Acknowledgement, Body, OUTCOME_REBUILT_IN_PLACE, Record, Restated};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::fs::MemFs;
use kvik_sink_api::BackupSink;
use support::*;

/// The restated segment's index in the source.
const N: usize = 1;

struct Restated3 {
    src: Source,
    new: (FileDescription, Vec<u8>),
    records: Vec<Record>,
}

/// Three segments sealed and copied (epochs 1 to 5); segment 2 rebuilt in place at restatement 1 (epoch 6) and its
/// new object's copy record (epoch 7).
fn history() -> Restated3 {
    let mut src = source(ID, 3, false);
    let m = MemSink::new();
    upload_files(&m, &mut src);
    let (old, plain) = src.segments[N].clone();
    let plain: Vec<u8> = plain.iter().map(|b| b ^ 0x5a).collect();
    let new = FileDescription {
        hash: sha256(&plain),
        ..old
    };
    let copy = |epoch, file: FileDescription, c: DeepCopy| {
        let body = CopyVerified {
            file,
            tier: Tier::Deep,
            copy: c,
        }
        .to_body();
        Record::new(epoch, 0, 11, body)
    };
    let mut records = vec![
        Record::new(1, 0, 10, Body::Empty),
        Record::new(
            2,
            0,
            11,
            Body::Sealed(src.segments.iter().map(|(d, _)| d.clone()).collect()),
        ),
    ];
    for (i, (d, _)) in src.segments.iter().enumerate() {
        records.push(copy(
            i as u64 + 3,
            d.clone(),
            src.copies[&d.file_ref()].clone(),
        ));
    }
    records.push(Record::new(
        6,
        0,
        12,
        Body::Acknowledgement(Acknowledgement {
            outcome: Some(OUTCOME_REBUILT_IN_PLACE),
            restated: Some(Restated {
                restatement: 1,
                description: new.clone(),
            }),
            ..Acknowledgement::default()
        }),
    ));
    let sealed = sealed_object(&new, &plain);
    records.push(copy(
        7,
        new.clone(),
        DeepCopy {
            size: sealed.len() as u64,
            sha256: sha256(&sealed),
            restatement: 1,
        },
    ));
    Restated3 {
        src,
        new: (new, plain),
        records,
    }
}

fn sealed_object(d: &FileDescription, plain: &[u8]) -> Vec<u8> {
    let k = Keys::new(ID).file(d, 1);
    TestEnvelope::new(KEY).seal(&k, plain).unwrap()
}

/// The bucket after the first `upto` records went up, with `object` under the restated key if given.
fn bucket_at(h: &Restated3, upto: usize, object: Option<Vec<u8>>) -> MemSink {
    let mut src = source(ID, 3, false);
    let m = MemSink::new();
    upload_files(&m, &mut src);
    let mut previous = 0;
    for (i, r) in h.records[..upto].iter().enumerate() {
        put_record(&m, ID, previous, r);
        put_marker(&m, ID, 0, i as u64 + 1, Summary::of(&h.records[..=i]));
        previous = r.epoch;
    }
    if let Some(o) = object {
        let k = Keys::new(ID).file(&h.new.0, 1);
        let sha = sha256(&o);
        kvik_backup::fake::block_on(m.put(&k, o.into(), sha)).unwrap();
    }
    m
}

fn run(m: MemSink) -> (MemFs, kvik_backup::restore::Prepared, Outcome) {
    let fs = MemFs::new();
    let mut r = Restorer::new(
        Arc::new(m),
        Box::new(|_| TestEnvelope::new(KEY)),
        local(&fs),
        plan,
        Box::new(|| NONCE.fetch_add(1, Ordering::Relaxed)),
        cfg(PlanMode::Full),
    );
    let (p, o) = restore(&mut r).unwrap();
    (fs, p, o)
}

fn with_new(h: &Restated3) -> Source {
    let mut s = source(ID, 3, false);
    s.segments[N] = h.new.clone();
    s
}

#[test]
fn a_restore_reads_the_key_its_records_give() {
    let h = history();
    let object = sealed_object(&h.new.0, &h.new.1);
    // Records before outcome 6: the first key, whatever the bucket holds under a later one.
    let (fs, p, o) = run(bucket_at(&h, 5, Some(object.clone())));
    assert_installed(&fs, &h.src, &[]);
    assert!(o.lost.is_empty() && p.unnamed.is_empty());
    assert!(p.record.files.iter().all(|f| f.copy.restatement == 0));
    // Every record: the restated key, carried into the restore record.
    let (fs, p, o) = run(bucket_at(&h, 7, Some(object)));
    assert_installed(&fs, &with_new(&h), &[]);
    assert!(o.lost.is_empty() && p.unnamed.is_empty());
    let f = &p.record.files[N];
    assert_eq!(
        (f.description.clone(), f.copy.restatement),
        (h.new.0.clone(), 1)
    );
    let c =
        Catalogue::replay(&[Record::new(1, p.record.generation, 0, p.record.to_body())]).unwrap();
    assert_eq!(c.file(h.new.0.file_ref()).unwrap().restatement, 1);
}

#[test]
fn records_ending_inside_the_window_restore_the_restated_object_rule_w() {
    let h = history();
    let (fs, p, o) = run(bucket_at(&h, 6, Some(sealed_object(&h.new.0, &h.new.1))));
    assert_installed(&fs, &with_new(&h), &[]);
    assert!(o.lost.is_empty());
    assert_eq!(p.record.restored_end, (0, 30));
    assert_eq!(p.record.files[N].copy.restatement, 1);
}

#[test]
fn records_ending_inside_the_window_with_no_restated_object_end_the_log_there() {
    let h = history();
    let (fs, p, _) = run(bucket_at(&h, 6, None));
    assert_eq!(p.record.restored_end, (0, 10));
    assert_eq!(fs.read(&segment_path(&h.new.0)), None);
}

#[test]
fn an_object_under_the_restated_key_with_other_plaintext_is_lost_not_installed() {
    let h = history();
    let wrong = sealed_object(&h.new.0, b"not the rebuilt segment");
    let (fs, p, o) = run(bucket_at(&h, 6, Some(wrong)));
    assert_eq!(p.record.restored_end, (0, 30));
    assert_eq!(fs.read(&segment_path(&h.new.0)), None);
    assert_eq!(
        o.lost.iter().map(|l| l.0).collect::<Vec<_>>(),
        [h.new.0.file_ref()]
    );
}

#[test]
fn a_segment_of_restatement_0_without_a_copy_record_still_ends_the_log() {
    let h = history();
    let (fs, p, _) = run(bucket_at(&h, 3, None));
    assert_eq!(p.record.restored_end, (0, 10));
    assert_eq!(fs.read(&segment_path(&h.src.segments[N].0)), None);
}

#[test]
fn a_restore_from_every_record_prefix_installs_the_bytes_its_records_give() {
    let h = history();
    let old = h.src.segments[N].1.clone();
    let new = h.new.1.clone();
    for upto in 2..=7 {
        for present in [false, true] {
            let object = present.then(|| sealed_object(&h.new.0, &new));
            let (fs, _, _) = run(bucket_at(&h, upto, object));
            let got = fs.read(&segment_path(&h.new.0));
            let want = match (upto, present) {
                (4 | 5, _) => Some(old.clone()),
                (6 | 7, true) => Some(new.clone()),
                _ => None,
            };
            assert_eq!(
                got, want,
                "prefix {upto}, restated object present: {present}"
            );
        }
    }
}
