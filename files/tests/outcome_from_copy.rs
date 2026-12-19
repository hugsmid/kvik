//! `0x24` outcome 5, a file finding replaced from a verified copy (`format.md` A.14, restore-83 2.4 S6).

mod support;

use std::fs;
use std::path::PathBuf;

use kvik_files::catalogue::Catalogue;
use kvik_files::corruption::Corruption;
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileClass, FileDescription, FileRef};
use kvik_files::image::read;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{
    Acknowledgement, Body, OUTCOME_FROM_COPY, OUTCOME_OPERATOR, OUTCOME_READS_CLEAN, Publish,
    Record,
};
use kvik_log::manifest::read_manifest;
use support::*;

fn golden_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/repaired-from-copy.manifest")
}

fn file5() -> FileDescription {
    compacted(5, FileClass::Current, (1, 10), &[seg_ref(1)])
}

fn quarantine(epoch: u64, d: FileDescription) -> Record {
    let q = Quarantine {
        file: d,
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    Record::new(epoch, 0, T0 + epoch as i64, q.to_body())
}

fn finding(file: FileRef, epoch: u64) -> Corruption {
    Corruption::File { file, epoch }
}

fn ack(epoch: u64, outcome: u8, seen: Vec<Corruption>) -> Record {
    Record::new(
        epoch,
        0,
        T0 + epoch as i64,
        Body::Acknowledgement(Acknowledgement {
            outcome: Some(outcome),
            seen,
            ..Acknowledgement::default()
        }),
    )
}

/// Segments 1 and 2 sealed; compacted file 5 over segment 1; segment 2 and file 5 quarantined (epochs 3 and 4);
/// both replaced from a copy (outcome 5, epochs 5 and 6).
fn repaired_records() -> Vec<Record> {
    vec![
        Record::new(
            1,
            0,
            T0,
            Body::Sealed(vec![segment(1, 1, 10), segment(2, 11, 20)]),
        ),
        Record::new(
            2,
            0,
            T0 + 2,
            Body::Publish(Publish {
                published: vec![file5()],
                retired: vec![],
                layouts: vec![layout_of(&file5())],
                left_out: vec![],
            }),
        ),
        quarantine(3, segment(2, 11, 20)),
        quarantine(4, file5()),
        ack(5, OUTCOME_FROM_COPY, vec![finding(seg_ref(2), 3)]),
        ack(6, OUTCOME_FROM_COPY, vec![finding(comp_ref(5), 4)]),
    ]
}

#[test]
fn the_repaired_from_copy_golden_file_is_what_the_generator_writes_and_folds_as_it_shows() {
    let records = repaired_records();
    let bytes = manifest_bytes(&records);
    if std::env::var_os("KVIK_BLESS_GOLDEN").is_some() {
        fs::write(golden_path(), &bytes).unwrap();
    }
    assert_eq!(fs::read(golden_path()).unwrap(), bytes);
    let img = read(&bytes, &STORE_ID).unwrap();
    assert!(!img.torn && !img.is_corrupt());
    let back: Vec<Record> = img.records().cloned().collect();
    assert_eq!(back, records);
    assert_eq!(manifest_bytes(&back), bytes);
    assert_eq!(
        read_manifest(&bytes, &STORE_ID).unwrap().records.len(),
        records.len()
    );
    let c = Catalogue::replay(&records).unwrap();
    assert!(c.quarantined().is_empty());
    assert!(Damaged::of([], &c).iter().next().is_none());
    assert!(c.seen().is_empty(), "a replacement sees nothing");
}

#[test]
fn an_operator_sees_a_finding_replaced_from_a_copy_later() {
    let mut records = repaired_records();
    records.push(ack(7, OUTCOME_OPERATOR, vec![finding(seg_ref(2), 3)]));
    let c = Catalogue::replay(&records).unwrap();
    assert!(c.seen().contains(&finding(seg_ref(2), 3)));
    assert!(!c.seen().contains(&finding(comp_ref(5), 4)));
    assert!(c.quarantined().is_empty());
}

#[test]
fn a_replacement_clears_only_its_own_finding() {
    let mut records = repaired_records();
    records.truncate(5);
    let c = Catalogue::replay(&records).unwrap();
    assert_eq!(c.quarantined().get(&comp_ref(5)), Some(&4));
    assert!(!c.quarantined().contains_key(&seg_ref(2)));
}

#[test]
fn outcome_5_names_exactly_one_file_finding_and_nothing_else() {
    let f = finding(seg_ref(2), 3);
    let bad = [
        Acknowledgement {
            seen: vec![f, finding(comp_ref(5), 4)],
            ..Acknowledgement::default()
        },
        Acknowledgement {
            seen: vec![Corruption::Record(3)],
            ..Acknowledgement::default()
        },
        Acknowledgement {
            seen: vec![f],
            rebuild: Some(3),
            ..Acknowledgement::default()
        },
        Acknowledgement {
            seen: vec![f],
            losses: vec![kvik_files::record::AckedLoss {
                identity: (0, 4),
                first: (0, 4),
                last: (0, 6),
            }],
            ..Acknowledgement::default()
        },
    ];
    for mut a in bad {
        a.outcome = Some(OUTCOME_FROM_COPY);
        let r = Record::new(5, 0, T0, Body::Acknowledgement(a.clone()));
        assert!(r.encode().is_err(), "{a:?}");
    }
}

#[test]
fn a_log_segment_is_replaced_from_a_copy_but_never_read_back_clean() {
    assert!(
        ack(5, OUTCOME_FROM_COPY, vec![finding(seg_ref(2), 3)])
            .encode()
            .is_ok()
    );
    assert!(
        ack(5, OUTCOME_READS_CLEAN, vec![finding(seg_ref(2), 3)])
            .encode()
            .is_err()
    );
}

/// The parsers before outcome 5 refused a one-byte field 3 other than 3 or 4 by version, before any other field was
/// read (Q-7300, Q-7840): an older binary refuses this manifest rather than folding the finding as seen.
#[test]
fn a_parser_that_defines_outcomes_3_and_4_only_refuses_outcome_5() {
    let bytes = manifest_bytes(&repaired_records());
    let img = read(&bytes, &STORE_ID).unwrap();
    let r = img.records.last().unwrap();
    let block = &bytes[r.offset as usize..];
    assert_eq!(block[0], kvik_files::record::record_type::ACKNOWLEDGEMENT);
    assert_eq!(block[1] & kvik_log::block::FLAG_SKIPPABLE, 0);
    let Body::Acknowledgement(a) = &r.record.body else {
        unreachable!()
    };
    let outcome = a.outcome.unwrap();
    assert!(!matches!(outcome, 3 | 4), "{outcome}");
}
