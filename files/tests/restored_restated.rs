//! `0x25` field 16, a restored log segment's restatement (`format.md` A.14; self-repair Amendment 2, F-9).

mod support;

use std::fs;
use std::path::PathBuf;

use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::desc::FileDescription;
use kvik_files::image::read;
use kvik_files::record::{Body, Record, RecordError};
use kvik_files::restore::{RestoreRecord, RestoredFile};
use kvik_files::tier::DeepCopy;
use kvik_log::mark::ResetStamp;
use support::*;

const NAME: &str = "restored-restated.manifest";

fn restored(description: FileDescription, restatement: u32) -> RestoredFile {
    RestoredFile {
        description,
        tier: Tier::Hot,
        copy: DeepCopy {
            size: 4096,
            sha256: [7; 32],
            restatement,
        },
    }
}

/// A restore into generation 1 of segments 1 (restatement 2), 2 (restatement 0) and 3 (restatement 1).
fn record() -> RestoreRecord {
    RestoreRecord {
        file_losses: Vec::new(),
        file_loss_acks: Vec::new(),
        generation: 1,
        stamp: ResetStamp {
            sequence: 1,
            nonce: 9,
        },
        source_generation: 0,
        restored_end: (0, 30),
        carried_ends: Vec::new(),
        losses: Vec::new(),
        acknowledgements: Vec::new(),
        entry_losses: Vec::new(),
        files: vec![
            restored(segment(1, 1, 10), 2),
            restored(segment(2, 11, 20), 0),
            restored(segment(3, 21, 30), 1),
        ],
        drill: false,
    }
}

fn fields(r: &RestoreRecord) -> Vec<(u16, Vec<u8>)> {
    match r.to_body() {
        Body::Other { fields, .. } => fields,
        other => panic!("{other:?}"),
    }
}

fn decode(fields: Vec<(u16, Vec<u8>)>) -> Result<RestoreRecord, RecordError> {
    RestoreRecord::from_body(&Body::Other {
        record_type: kvik_files::record::record_type::RESTORE,
        skippable: false,
        fields,
    })
    .unwrap()
}

fn restated(generation: u32, n: u32, file_id: u64) -> (u16, Vec<u8>) {
    let mut v = generation.to_le_bytes().to_vec();
    v.extend_from_slice(&n.to_le_bytes());
    v.extend_from_slice(&file_id.to_le_bytes());
    (16, v)
}

#[test]
fn the_restored_restated_golden_file_is_what_the_generator_writes_and_folds_as_it_shows() {
    let records = [Record::new(1, 1, T0, record().to_body())];
    let bytes = manifest_bytes(&records);
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(NAME);
    if std::env::var_os("KVIK_BLESS_GOLDEN").is_some() {
        fs::write(&path, &bytes).unwrap();
    }
    assert_eq!(fs::read(&path).unwrap(), bytes, "{NAME}");
    let img = read(&bytes, &STORE_ID).unwrap();
    let back: Vec<Record> = img.records().cloned().collect();
    assert_eq!(back, records);
    let c = Catalogue::replay(&back).unwrap();
    for (id, n) in [(1, 2), (2, 0), (3, 1)] {
        let e = c.file(seg_ref(id)).unwrap();
        assert_eq!(e.restatement, n, "segment {id}");
        assert_eq!(e.deep.as_ref().unwrap().restatement, n, "segment {id}");
    }
}

#[test]
fn field_16_is_written_exactly_for_restated_segments_in_order() {
    let f: Vec<_> = fields(&record())
        .into_iter()
        .filter(|(id, _)| *id == 16)
        .collect();
    assert_eq!(f, [restated(0, 2, 1), restated(0, 1, 3)]);
    let mut none = record();
    none.files.iter_mut().for_each(|f| f.copy.restatement = 0);
    assert!(fields(&none).iter().all(|(id, _)| *id != 16));
}

#[test]
fn field_16_of_zero_out_of_order_naming_no_segment_or_misshapen_is_refused() {
    let without: Vec<_> = fields(&record())
        .into_iter()
        .filter(|(id, _)| *id != 16)
        .collect();
    let with = |extra: Vec<(u16, Vec<u8>)>| {
        let mut f = without.clone();
        f.extend(extra);
        decode(f)
    };
    assert_eq!(
        with(vec![restated(0, 2, 1), restated(0, 1, 3)]),
        Ok(record())
    );
    for bad in [
        vec![restated(0, 0, 1)],
        vec![restated(0, 1, 3), restated(0, 2, 1)],
        vec![restated(0, 1, 3), restated(0, 1, 3)],
        vec![restated(0, 1, 9)],
        vec![restated(1, 1, 1)],
        vec![(16, vec![0; 15])],
        vec![(16, vec![0; 17])],
    ] {
        assert!(
            matches!(with(bad.clone()), Err(RecordError::Invalid(_))),
            "{bad:?}"
        );
    }
}

#[test]
fn a_restatement_on_a_file_that_is_not_a_segment_fails_the_check() {
    let mut r = record();
    r.files.push(restored(
        compacted(
            8,
            kvik_files::desc::FileClass::Current,
            (0, 9),
            &[seg_ref(1)],
        ),
        1,
    ));
    assert!(r.check().is_err());
}

#[test]
fn a_parser_that_predates_field_16_refuses_it_as_an_unknown_critical_field() {
    let defined: Vec<u16> = (1..=10).chain([14, 15]).collect();
    let f = fields(&record());
    let unknown: Vec<u16> = f
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| *id < 0x8000 && !defined.contains(id))
        .collect();
    assert_eq!(unknown.first(), Some(&16));
}
