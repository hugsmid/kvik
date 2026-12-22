//! `0x24` outcome 6, a log segment rebuilt in place, and `0x27` field 5, the copy's restatement (`format.md` A.14;
//! self-repair Amendment 2, F-2, F-3, F-8).

mod support;

use std::fs;
use std::path::PathBuf;

use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::corruption::Corruption;
use kvik_files::desc::FileDescription;
use kvik_files::image::read;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{
    Acknowledgement, Body, OUTCOME_REBUILT_IN_PLACE, RECORD_PREFIX, Record, Restated, record_type,
};
use kvik_files::residence::{RELEASED_DEEP, RELEASED_NO_COPY, Residence};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::block::{BLOCK_HEADER_LEN, BlockHeader, FLAG_SKIPPABLE};
use kvik_log::manifest::read_manifest;
use support::*;

fn golden(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

/// Segment 1 as rebuilt: its tail cut to position 8 and its bytes hashed anew.
fn rebuilt() -> FileDescription {
    let mut d = segment(1, 1, 8);
    d.hash[31] = 0xA5;
    d
}

fn finding() -> Corruption {
    Corruption::File {
        file: seg_ref(1),
        epoch: 2,
    }
}

fn quarantine(epoch: u64, d: FileDescription) -> Record {
    let q = Quarantine {
        file: d,
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    Record::new(epoch, 0, T0 + epoch as i64, q.to_body())
}

fn copy(epoch: u64, file: FileDescription, restatement: u32) -> Record {
    let c = CopyVerified {
        file,
        tier: Tier::Deep,
        copy: DeepCopy {
            size: 4096,
            sha256: [7; 32],
            restatement,
        },
    };
    Record::new(epoch, 0, T0 + epoch as i64, c.to_body())
}

fn restate(
    epoch: u64,
    description: FileDescription,
    restatement: u32,
    seen: Vec<Corruption>,
) -> Record {
    Record::new(
        epoch,
        0,
        T0 + epoch as i64,
        Body::Acknowledgement(Acknowledgement {
            outcome: Some(OUTCOME_REBUILT_IN_PLACE),
            seen,
            restated: Some(Restated {
                restatement,
                description,
            }),
            ..Acknowledgement::default()
        }),
    )
}

/// Segments 1 and 2 sealed; segment 1 quarantined (epoch 2); deep copies of both (epochs 3 and 4); segment 1
/// rebuilt in place at restatement 1 with its tail cut, clearing the finding (outcome 6, epoch 5).
fn restated_records() -> Vec<Record> {
    vec![
        Record::new(
            1,
            0,
            T0,
            Body::Sealed(vec![segment(1, 1, 10), segment(2, 11, 20)]),
        ),
        quarantine(2, segment(1, 1, 10)),
        copy(3, segment(1, 1, 10), 0),
        copy(4, segment(2, 11, 20), 0),
        restate(5, rebuilt(), 1, vec![finding()]),
    ]
}

/// The above, then a deep copy of the rebuilt segment 1 under restatement 1 (epoch 6, field 5 present).
fn restated_copy_records() -> Vec<Record> {
    let mut r = restated_records();
    r.push(copy(6, rebuilt(), 1));
    r
}

fn check_golden(name: &str, records: &[Record]) -> Catalogue {
    let bytes = manifest_bytes(records);
    if std::env::var_os("KVIK_BLESS_GOLDEN").is_some() {
        fs::write(golden(name), &bytes).unwrap();
    }
    assert_eq!(fs::read(golden(name)).unwrap(), bytes, "{name}");
    let img = read(&bytes, &STORE_ID).unwrap();
    assert!(!img.torn && !img.is_corrupt());
    let back: Vec<Record> = img.records().cloned().collect();
    assert_eq!(back, records);
    assert_eq!(manifest_bytes(&back), bytes);
    assert_eq!(
        read_manifest(&bytes, &STORE_ID).unwrap().records.len(),
        records.len()
    );
    Catalogue::replay(records).unwrap()
}

#[test]
fn the_restated_segment_golden_file_is_what_the_generator_writes_and_folds_as_it_shows() {
    let c = check_golden("restated-segment.manifest", &restated_records());
    let e = c.file(seg_ref(1)).unwrap();
    assert_eq!(e.description, rebuilt());
    assert_eq!(e.restatement, 1);
    assert_eq!(e.deep, None);
    assert!(c.quarantined().is_empty());
    assert!(!c.damaged_on_hot(seg_ref(1)));
    assert!(c.seen().is_empty(), "a rebuild in place sees nothing");
    let two = c.file(seg_ref(2)).unwrap();
    assert_eq!(
        (two.restatement, two.deep.as_ref().map(|d| d.restatement)),
        (0, Some(0))
    );
}

#[test]
fn the_restated_copy_golden_file_is_what_the_generator_writes_and_folds_as_it_shows() {
    let c = check_golden("restated-copy.manifest", &restated_copy_records());
    let e = c.file(seg_ref(1)).unwrap();
    assert_eq!(e.deep.as_ref().map(|d| d.restatement), Some(1));
    assert!(e.verified.contains(&Tier::Deep));
}

/// The field ids of one encoded record block, in order, and whether the block is skippable.
fn fields_of(block: &[u8]) -> (u8, bool, Vec<(u16, Vec<u8>)>) {
    let h = BlockHeader::decode(block[..BLOCK_HEADER_LEN].try_into().unwrap()).unwrap();
    let body = &block[BLOCK_HEADER_LEN..BLOCK_HEADER_LEN + h.body_len as usize];
    let list = &body[RECORD_PREFIX..];
    let mut out = vec![];
    let mut at = 0;
    while at + 4 <= list.len() {
        let id = u16::from_le_bytes([list[at], list[at + 1]]);
        let len = usize::from(u16::from_le_bytes([list[at + 2], list[at + 3]]));
        out.push((id, list[at + 4..at + 4 + len].to_vec()));
        at = (at + 4 + len).div_ceil(4) * 4;
    }
    (h.block_type, h.flags & FLAG_SKIPPABLE != 0, out)
}

/// The refusal of a parser that predates this change (A.14 at the self-repair premises): a critical field its
/// type does not define, or a one-byte outcome other than 1 to 5, is a version refusal naming the field.
fn older_refusal((t, skippable, fields): &(u8, bool, Vec<(u16, Vec<u8>)>)) -> Option<u16> {
    let defined: &[u16] = match *t {
        record_type::ACKNOWLEDGEMENT => &[1, 2, 3, 4, 5],
        record_type::TIER_MOVE => &[1, 2, 3, 4],
        _ => return None,
    };
    if *skippable {
        return None;
    }
    if let Some((id, _)) = fields
        .iter()
        .find(|(id, _)| *id < 0x8000 && *id != 100 && !defined.contains(id))
    {
        return Some(*id);
    }
    fields
        .iter()
        .find(|(id, _)| *t == record_type::ACKNOWLEDGEMENT && *id == 3)
        .filter(|(_, v)| matches!(v[..], [o] if !(1..=5).contains(&o)))
        .map(|_| 3)
}

#[test]
fn a_parser_that_predates_the_rebuild_in_place_refuses_outcome_6_by_version() {
    let block = restate(5, rebuilt(), 1, vec![finding()]).encode().unwrap();
    let (t, skippable, fields) = fields_of(&block);
    assert_eq!(older_refusal(&(t, skippable, fields.clone())), Some(6));
    let outcome_alone: Vec<_> = fields.into_iter().filter(|(id, _)| *id != 6).collect();
    assert_eq!(older_refusal(&(t, skippable, outcome_alone)), Some(3));
}

#[test]
fn a_parser_that_predates_the_copy_restatement_refuses_field_5_and_reads_a_copy_without_it() {
    let with = fields_of(&copy(6, rebuilt(), 1).encode().unwrap());
    assert_eq!(older_refusal(&with), Some(5));
    let without = fields_of(&copy(4, segment(2, 11, 20), 0).encode().unwrap());
    assert_eq!(older_refusal(&without), None);
    assert!(without.2.iter().all(|(id, _)| *id <= 4));
}

fn released_then_restated(residence: u8, deep: bool) -> Vec<Record> {
    let mut r = vec![Record::new(
        1,
        0,
        T0,
        Body::Sealed(vec![segment(1, 1, 10), segment(2, 11, 20)]),
    )];
    if deep {
        r.push(copy(2, segment(1, 1, 10), 0));
    }
    let e = r.len() as u64 + 1;
    r.push(Record::new(
        e,
        0,
        T0 + e as i64,
        Residence {
            segments: vec![segment(1, 1, 10)],
            residence,
        }
        .to_body(),
    ));
    r.push(restate(e + 1, rebuilt(), 1, vec![]));
    r
}

#[test]
fn outcome_6_over_a_segment_released_with_a_deep_copy_is_refused() {
    let r = released_then_restated(RELEASED_DEEP, true);
    Catalogue::replay(&r[..r.len() - 1]).unwrap();
    assert!(Catalogue::replay(&r).is_err());
}

#[test]
fn outcome_6_over_a_segment_released_with_no_copy_is_refused() {
    let r = released_then_restated(RELEASED_NO_COPY, false);
    Catalogue::replay(&r[..r.len() - 1]).unwrap();
    assert!(Catalogue::replay(&r).is_err());
}
