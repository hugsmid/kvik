//! Manifest records (`format.md` A.14): round trips, canonical bytes, strict checks, golden files, and that the
//! log's own manifest reader reads what this crate writes.

mod support;

use std::fs;
use std::path::PathBuf;

use kvik_files::catalogue::Tier;
use kvik_files::desc::{FileClass, kind};
use kvik_files::image::read;
use kvik_files::record::{
    AckedLoss, Acknowledgement, Body, EncodeError, Publish, Rebuild, Record, RecordError,
    is_canonical, record_type,
};
use kvik_files::restore::{RestoreRecord, RestoredFile};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::Element;
use kvik_log::block::{FLAG_SKIPPABLE, encode_block};
use kvik_log::manifest::{LossCause, LostRange, RECORD_LOST_RANGE, encode_record, read_manifest};
use kvik_log::mark::ResetStamp;
use proptest::prelude::*;
use support::*;

fn decode_block(b: &[u8]) -> Result<Record, RecordError> {
    let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    Record::decode(b[0], b[1] & FLAG_SKIPPABLE != 0, &b[16..16 + len])
}

proptest! {
    #[test]
    fn a_record_round_trips_and_its_bytes_are_canonical(r in record()) {
        let b = r.encode().unwrap();
        prop_assert_eq!(b.len() % 8, 0);
        prop_assert_eq!(decode_block(&b), Ok(r.clone()));
        prop_assert!(is_canonical(&b));
        // Decoding and encoding again gives the same bytes.
        prop_assert_eq!(decode_block(&b).unwrap().encode().unwrap(), b);
    }

    #[test]
    fn a_damaged_record_is_never_read_as_another(r in record(), at in any::<prop::sample::Index>(), bit in 0u8..8) {
        let mut b = r.encode().unwrap();
        let i = at.index(b.len());
        b[i] ^= 1 << bit;
        let mut m = manifest_bytes(&[Record::new(1, 0, T0, Body::Empty)]);
        m.extend(&b);
        // The damaged record is invalid or, if the damage hit only padding, still the same record.
        let img = read(&m, &STORE_ID);
        if let Ok(img) = img && img.records.len() == 2 {
            prop_assert_eq!(&img.records[1].record, &r);
        }
    }

    #[test]
    fn the_log_reader_reads_every_manifest_this_crate_writes(h in history()) {
        let bytes = manifest_bytes(&h.records);
        let ours = read(&bytes, &STORE_ID).unwrap();
        let theirs = read_manifest(&bytes, &STORE_ID).unwrap();
        prop_assert_eq!(theirs.records.len(), ours.records.len());
        prop_assert!(!theirs.torn);
        let epochs: Vec<u64> = theirs.records.iter().map(|r| r.epoch).collect();
        let want: Vec<u64> = h.records.iter().map(|r| r.epoch).collect();
        prop_assert_eq!(epochs, want);
        let lost: Vec<_> = h.records.iter().filter_map(|r| match &r.body {
            Body::LostRange(l) => Some(l.clone()),
            _ => None,
        }).collect();
        prop_assert_eq!(theirs.lost_ranges().cloned().collect::<Vec<_>>(), lost);
    }
}

fn publish() -> Body {
    Body::Publish(Publish {
        left_out: Vec::new(),
        layouts: Vec::new(),
        published: vec![compacted(
            5,
            FileClass::Current,
            (1, 20),
            &[seg_ref(1), seg_ref(2)],
        )],
        retired: vec![compacted(3, FileClass::Current, (1, 9), &[seg_ref(1)])],
    })
}

#[test]
fn the_checks_of_each_record_type() {
    let ok = |b: Body| Record::new(2, 0, T0, b).encode().is_ok();
    assert!(ok(publish()));
    // A publish naming nothing, a file twice, a file both published and retired, out of order.
    assert!(!ok(Body::Publish(Publish::default())));
    let d = compacted(5, FileClass::Current, (1, 20), &[seg_ref(1)]);
    assert!(!ok(Body::Publish(Publish {
        left_out: Vec::new(),
        layouts: Vec::new(),
        published: vec![d.clone(), d.clone()],
        retired: vec![]
    })));
    assert!(!ok(Body::Publish(Publish {
        left_out: Vec::new(),
        layouts: Vec::new(),
        published: vec![d.clone()],
        retired: vec![d.clone()]
    })));
    let e = compacted(4, FileClass::Current, (1, 20), &[seg_ref(1)]);
    assert!(!ok(Body::Publish(Publish {
        left_out: Vec::new(),
        layouts: Vec::new(),
        published: vec![d.clone(), e.clone()],
        retired: vec![]
    })));
    // A sealed-segment record names log segments only.
    assert!(ok(Body::Sealed(vec![segment(1, 1, 5)])));
    assert!(!ok(Body::Sealed(vec![d])));
    assert!(!ok(Body::Sealed(vec![])));
    // A lost range in order; an acknowledgement naming something, in order.
    assert!(!ok(Body::LostRange(lost(
        5,
        6,
        5,
        LossCause::Unknown,
        false
    ))));
    assert!(!ok(Body::Acknowledgement(Acknowledgement::default())));
    let a = |i| AckedLoss {
        identity: (0, i),
        first: (0, i),
        last: (0, i),
    };
    assert!(!ok(Body::Acknowledgement(Acknowledgement {
        seen: Vec::new(),
        outcome: None,
        restored: None,
        losses: vec![a(5), a(4)],
        rebuild: None,
        restated: None,
    })));
    assert!(ok(Body::Acknowledgement(Acknowledgement {
        seen: Vec::new(),
        outcome: None,
        restored: None,
        losses: vec![],
        rebuild: Some(3),
        restated: None,
    })));
    assert!(!ok(Body::Rebuild(Rebuild {
        floors: vec![(2, 1), (1, 1)],
        ..Rebuild::default()
    })));
}

/// The bytes of a block of type `t` with `fields` after the record prefix of epoch 2.
fn raw(t: u8, flags: u8, fields: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&2u64.to_le_bytes());
    body.extend_from_slice(&[0; 16]);
    for (id, v) in fields {
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&(v.len() as u16).to_le_bytes());
        body.extend_from_slice(v);
        body.resize(body.len().div_ceil(4) * 4, 0);
    }
    let mut out = Vec::new();
    encode_block(t, flags, &body, &mut out).unwrap();
    out
}

#[test]
fn unknown_elements_are_refused_or_skipped_by_the_critical_and_ignorable_rule() {
    // An unknown critical field of a known type is a version refusal; an ignorable one is kept and skipped.
    let b = raw(record_type::EMPTY, 0, &[(7, vec![1])]);
    assert_eq!(
        decode_block(&b),
        Err(RecordError::Unsupported(Element::Field {
            entry_type: record_type::EMPTY,
            field: 7
        }))
    );
    let b = raw(record_type::EMPTY, 0, &[(0x8001, vec![1, 2])]);
    let r = decode_block(&b).unwrap();
    assert_eq!(r.ignorable, vec![(0x8001, vec![1, 2])]);
    assert!(is_canonical(&b));
    // An unknown critical record type is refused; with `skippable` it is carried as a field list.
    assert_eq!(
        decode_block(&raw(0x51, 0, &[])),
        Err(RecordError::Unsupported(Element::BlockType(0x51)))
    );
    let b = raw(
        0x51,
        FLAG_SKIPPABLE,
        &[
            (1, vec![9]),
            (100, 7u64.to_le_bytes().to_vec()),
            (200, vec![]),
        ],
    );
    let r = decode_block(&b).unwrap();
    assert_eq!(r.old_epoch, Some(7));
    assert!(is_canonical(&b));
    // A reserved type (restore, quarantine) is carried as a field list, field 100 added in order.
    let b = raw(
        record_type::QUARANTINE,
        0,
        &[(1, vec![1; 12]), (0x8001, vec![2])],
    );
    let mut r = decode_block(&b).unwrap();
    r.old_epoch = Some(2);
    let again = r.encode().unwrap();
    assert_eq!(decode_block(&again).unwrap(), r);
    assert!(is_canonical(&again));
    // A cause A.14 does not define is a version refusal (Q-7300); field 100 twice is invalid.
    let l = Record::new(
        2,
        0,
        T0,
        Body::LostRange(lost(1, 1, 2, LossCause::Unknown, false)),
    );
    let mut b = l.encode().unwrap();
    let cause_at = b.windows(4).position(|w| w == [7, 0, 1, 0]).unwrap();
    b[cause_at + 4] = 6;
    let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    assert_eq!(
        Record::decode(b[0], false, &b[16..16 + len]),
        Err(RecordError::Unsupported(Element::FieldValue {
            entry_type: record_type::LOST_RANGE,
            field: 7,
            value: 6
        }))
    );
    let twice = raw(
        record_type::EMPTY,
        0,
        &[
            (100, 1u64.to_le_bytes().to_vec()),
            (100, 1u64.to_le_bytes().to_vec()),
        ],
    );
    assert!(matches!(decode_block(&twice), Err(RecordError::Invalid(_))));
    // Fields out of canonical order are read but not canonical.
    let r = Record::new(
        2,
        0,
        0,
        Body::Acknowledgement(Acknowledgement {
            seen: Vec::new(),
            outcome: None,
            restored: None,
            losses: vec![],
            rebuild: Some(3),
            restated: None,
        }),
    );
    let mut fields = vec![(2u16, 3u64.to_le_bytes().to_vec())];
    fields.push((100, 1u64.to_le_bytes().to_vec()));
    let b = raw(record_type::ACKNOWLEDGEMENT, 0, &fields);
    assert!(is_canonical(&b));
    let swapped = raw(
        record_type::ACKNOWLEDGEMENT,
        0,
        &[fields[1].clone(), fields[0].clone()],
    );
    assert_eq!(decode_block(&swapped).unwrap().old_epoch, Some(1));
    assert!(!is_canonical(&swapped));
    assert_eq!(decode_block(&b).unwrap().body, r.body);
}

#[test]
fn a_rebuilt_lost_range_with_cause_unknown_is_read_by_the_log() {
    let records = vec![
        Record::new(1, 0, T0, Body::Empty),
        Record::new(
            2,
            0,
            T0,
            Body::LostRange(lost(4, 4, 6, LossCause::Unknown, false)),
        ),
        Record::new(3, 0, T0, publish()),
        Record::new(4, 0, T0, Body::Sealed(vec![segment(1, 1, 9)])),
        Record::new(5, 0, T0, Body::Empty),
    ];
    let m = read_manifest(&manifest_bytes(&records), &STORE_ID).unwrap();
    assert_eq!(m.records.len(), 5);
    assert_eq!(
        m.records[1].lost.as_ref().unwrap().cause,
        LossCause::Unknown
    );
}

/// A lost-range record carrying the reset stamp in force (field 13, `format.md` A.14) reads the same in this crate and
/// in the log, whichever wrote it.
#[test]
fn a_lost_range_with_a_reset_stamp_reads_the_same_in_both_crates() {
    let l = LostRange {
        stamp: Some(ResetStamp {
            sequence: 9,
            nonce: 7,
        }),
        ..lost(3, 3, 4, LossCause::TruncatedTail, false)
    };
    let ours = manifest_bytes(&[Record::new(1, 0, T0, Body::LostRange(l.clone()))]);
    let mut theirs = manifest_bytes(&[]);
    theirs.extend(encode_record(RECORD_LOST_RANGE, 1, 0, T0, Some(&l)));
    for bytes in [&ours, &theirs] {
        assert_eq!(
            read(bytes, &STORE_ID).unwrap().records[0].record.body,
            Body::LostRange(l.clone())
        );
        assert_eq!(
            read_manifest(bytes, &STORE_ID)
                .unwrap()
                .lost_ranges()
                .cloned()
                .collect::<Vec<_>>(),
            vec![l.clone()]
        );
    }
}

// ---- Golden files ----

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn every_record() -> Vec<Record> {
    let mut carried = Record::new(
        8,
        0,
        T0 + 8,
        Body::Acknowledgement(Acknowledgement {
            seen: Vec::new(),
            outcome: None,
            restored: None,
            losses: vec![AckedLoss {
                identity: (0, 4),
                first: (0, 4),
                last: (0, 6),
            }],
            rebuild: Some(6),
            restated: None,
        }),
    );
    carried.old_epoch = Some(3);
    vec![
        Record::new(1, 0, T0, Body::Empty),
        Record::new(
            2,
            0,
            T0 + 2,
            Body::Sealed(vec![segment(1, 1, 9), segment(2, 10, 20)]),
        ),
        Record::new(3, 0, T0 + 3, publish()),
        Record::new(
            4,
            0,
            T0 + 4,
            Body::LostRange(lost(4, 4, 6, LossCause::Corruption, false)),
        ),
        Record::new(
            5,
            0,
            T0 + 5,
            Body::LostRange(lost(4, 4, 7, LossCause::Unknown, true)),
        ),
        Record::new(
            6,
            0,
            T0 + 6,
            Body::Rebuild(Rebuild {
                presumed_epoch: 3,
                last_valid_before: 2,
                files_found: 4,
                losses_restated: 1,
                floors: vec![
                    (kind::LOG_SEGMENT, 3 + (1 << 32)),
                    (kind::COMPACTED, 5 + (1 << 32)),
                ],
                identities_rebuilt: 0,
                gaps: vec![(2, Some(4))],
            }),
        ),
        carried,
    ]
}

/// A restore record of generation 1 carrying one log-scoped loss and two file losses under one identity, the second
/// acknowledged.
fn restore_with_file_losses() -> Record {
    let file_loss = |file_id: u64| LostRange {
        positions: Some(4),
        file_id,
        offset: 0,
        length: 4096,
        ..lost(4, 4, 7, LossCause::Corruption, false)
    };
    Record::new(
        1,
        0,
        T0 + 1,
        RestoreRecord {
            generation: 1,
            stamp: ResetStamp {
                sequence: 1,
                nonce: 11,
            },
            source_generation: 0,
            restored_end: (0, 20),
            carried_ends: Vec::new(),
            losses: vec![lost(4, 4, 6, LossCause::Corruption, false)],
            acknowledgements: vec![AckedLoss {
                identity: (0, 4),
                first: (0, 4),
                last: (0, 6),
            }],
            entry_losses: Vec::new(),
            files: vec![RestoredFile {
                description: segment(1, 1, 20),
                tier: Tier::Hot,
                copy: DeepCopy {
                    size: 4096,
                    sha256: [7; 32],
                    restatement: 0,
                },
            }],
            file_losses: vec![file_loss(5), file_loss(6)],
            file_loss_acks: vec![((0, 4), 6)],
            log_loss_acks: Vec::new(),
            drill: false,
        }
        .to_body(),
    )
}

/// Every golden file, by name.
fn generate() -> Vec<(&'static str, Vec<u8>)> {
    let records = every_record();
    let all = manifest_bytes(&records);
    let mut out = vec![("every-record.manifest", all.clone())];
    // A torn tail: the last record cut after 24 bytes.
    let last = records.last().unwrap().encode().unwrap();
    let mut torn = all.clone();
    torn.truncate(all.len() - last.len() + 24);
    out.push(("torn-tail.manifest", torn));
    // A corrupt record: one bit of the third record's body flipped, the records after it intact.
    let mut bad = all;
    corrupt_record(&mut bad, &records, 2);
    out.push(("corrupt-record.manifest", bad));
    out.push((
        "restore-file-loss.manifest",
        manifest_bytes(&[restore_with_file_losses()]),
    ));
    out.push((
        "publish-left-out.manifest",
        manifest_bytes(&publish_left_out()),
    ));
    out
}

/// Segments 1 and 2 sealed, then compacted file 5 published over both, 3 positions of segment 1 left out
/// (field `0x8001`).
fn publish_left_out() -> Vec<Record> {
    let out = compacted(5, FileClass::Current, (1, 20), &[seg_ref(1), seg_ref(2)]);
    let mut l = layout_of(&out);
    l.positions[0].1 -= 3;
    l.fact_count -= 3;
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
            T0 + 1,
            Body::Publish(Publish {
                published: vec![out],
                retired: vec![],
                layouts: vec![l],
                left_out: vec![kvik_files::record::LeftOut {
                    generation: 0,
                    file_id: 1,
                    positions: 3,
                }],
            }),
        ),
    ]
}

#[test]
fn golden_files_are_what_the_generator_writes_and_read_as_they_show() {
    let files = generate();
    if std::env::var_os("KVIK_BLESS_GOLDEN").is_some() {
        for (name, bytes) in &files {
            fs::write(golden_dir().join(name), bytes).unwrap();
        }
    }
    for (name, bytes) in &files {
        let on_disk =
            fs::read(golden_dir().join(name)).unwrap_or_else(|_| panic!("{name} missing"));
        assert_eq!(&on_disk, bytes, "{name} differs from the generator");
    }
    let records = every_record();
    let img = read(&files[0].1, &STORE_ID).unwrap();
    assert_eq!(img.records().cloned().collect::<Vec<_>>(), records);
    assert!(!img.torn && !img.is_corrupt());
    // Decoding and encoding again gives the file byte for byte.
    assert_eq!(
        manifest_bytes(&img.records().cloned().collect::<Vec<_>>()),
        files[0].1
    );
    let img = read(&files[1].1, &STORE_ID).unwrap();
    assert_eq!((img.records.len(), img.torn), (records.len() - 1, true));
    let img = read(&files[2].1, &STORE_ID).unwrap();
    assert_eq!(img.records.len(), records.len() - 1);
    assert_eq!(img.corrupt.len(), 1);
    assert_eq!(img.corrupt[0].presumed_epoch(), 3);
    assert_eq!(img.corrupt[0].before_epoch, Some(4));
    let img = read(&files[3].1, &STORE_ID).unwrap();
    let restore = vec![restore_with_file_losses()];
    assert_eq!(img.records().cloned().collect::<Vec<_>>(), restore);
    assert_eq!(manifest_bytes(&restore), files[3].1);
    assert!(read_manifest(&files[3].1, &STORE_ID).is_ok());
}

/// Field 14 is critical and the block not skippable, so a binary whose parsers define `0x25` fields 1 to 10 only
/// refuses the record (a version refusal) rather than reading the restore without its file losses.
#[test]
fn a_restore_record_with_file_losses_is_refused_by_a_parser_that_defines_fields_1_to_10_only() {
    let r = restore_with_file_losses();
    assert_eq!(r.encode().unwrap()[1] & FLAG_SKIPPABLE, 0);
    let Body::Other {
        fields, skippable, ..
    } = r.body
    else {
        unreachable!()
    };
    assert!(!skippable);
    let undefined = fields
        .iter()
        .map(|(id, _)| *id)
        .find(|id| *id < 0x8000 && *id != 100 && !(1..=10).contains(id));
    assert_eq!(undefined, Some(14));
}

/// Field 15 is critical too, so a binary whose parsers define `0x25` fields up to 14 refuses a record carrying a
/// file-scoped loss's acknowledgement rather than restoring it unacknowledged (Q-8963).
#[test]
fn a_restore_record_with_file_loss_acks_is_refused_by_a_parser_that_defines_fields_up_to_14_only() {
    let Body::Other {
        fields, skippable, ..
    } = restore_with_file_losses().body
    else {
        unreachable!()
    };
    assert!(!skippable);
    let undefined = fields
        .iter()
        .map(|(id, _)| *id)
        .find(|id| *id < 0x8000 && *id != 100 && !(1..=14).contains(id));
    assert_eq!(undefined, Some(15));
}

fn copy_verified() -> impl Strategy<Value = CopyVerified> {
    (
        prop_oneof![description(kind::LOG_SEGMENT), description(kind::COMPACTED)],
        prop_oneof![Just(Tier::Hot), Just(Tier::Cold), Just(Tier::Deep)],
        any::<u64>(),
        any::<[u8; 32]>(),
    )
        .prop_map(|(file, tier, size, sha256)| CopyVerified {
            file,
            tier,
            copy: DeepCopy {
                size,
                sha256,
                restatement: 0,
            },
        })
}

proptest! {
    #[test]
    fn a_copy_verified_record_round_trips_through_its_block(c in copy_verified(), old in proptest::option::of(any::<u64>())) {
        let mut r = Record::new(5, 1, T0, c.to_body());
        r.old_epoch = old;
        let b = r.encode().unwrap();
        prop_assert!(is_canonical(&b));
        let back = decode_block(&b).unwrap();
        prop_assert_eq!(&back, &r);
        prop_assert_eq!(CopyVerified::from_body(&back.body), Some(Ok(c)));
    }
}

#[test]
fn the_checks_of_a_copy_verified_record() {
    let good = CopyVerified {
        file: segment(7, 1, 9),
        tier: Tier::Deep,
        copy: DeepCopy {
            size: 9,
            sha256: [4; 32],
            restatement: 0,
        },
    };
    let Body::Other { fields, .. } = good.to_body() else {
        panic!()
    };
    let with = |f: Vec<(u16, Vec<u8>)>| Body::Other {
        record_type: record_type::TIER_MOVE,
        skippable: false,
        fields: f,
    };
    let edit = |id: u16, v: Vec<u8>| {
        let f = fields
            .iter()
            .map(|(i, x)| (*i, if *i == id { v.clone() } else { x.clone() }))
            .collect();
        CopyVerified::from_body(&with(f)).unwrap()
    };
    assert!(edit(1, vec![1; 11]).is_err());
    let mut bad = segment(7, 1, 9).encode();
    bad[1] = 1;
    assert!(edit(1, bad).is_err());
    assert!(edit(2, vec![0]).is_err());
    assert!(edit(2, vec![4]).is_err());
    assert!(edit(3, vec![0; 7]).is_err());
    assert!(edit(4, vec![0; 31]).is_err());
    let mut twice = fields.clone();
    twice.push((4, vec![0; 32]));
    assert!(CopyVerified::from_body(&with(twice)).unwrap().is_err());
    assert!(
        CopyVerified::from_body(&with(fields[1..].to_vec()))
            .unwrap()
            .is_err()
    );
    for (v, why) in [
        (vec![], "a restatement not 4 bytes"),
        (0u32.to_le_bytes().to_vec(), "a restatement field of 0"),
    ] {
        let mut f5 = fields.clone();
        f5.push((5, v));
        assert_eq!(
            CopyVerified::from_body(&with(f5)).unwrap(),
            Err(RecordError::Invalid(why))
        );
    }
    let mut unknown = fields.clone();
    unknown.push((6, vec![]));
    assert_eq!(
        CopyVerified::from_body(&with(unknown)).unwrap(),
        Err(RecordError::Unsupported(Element::Field {
            entry_type: record_type::TIER_MOVE,
            field: 6
        }))
    );
    let mut ignorable = fields.clone();
    ignorable.push((0x8001, vec![1]));
    assert_eq!(
        CopyVerified::from_body(&with(ignorable)),
        Some(Ok(good.clone()))
    );
    assert_eq!(CopyVerified::from_body(&Body::Empty), None);
    assert_eq!(CopyVerified::from_body(&with(fields)), Some(Ok(good)));
}

#[test]
fn a_restatement_on_a_cold_copy_record_is_refused() {
    // Q-11842: field 5 names a deep object's key, so it has one byte form, on a deep copy alone.
    let mut cold = CopyVerified {
        file: segment(7, 1, 9),
        tier: Tier::Cold,
        copy: DeepCopy {
            size: 9,
            sha256: segment(7, 1, 9).hash,
            restatement: 9,
        },
    };
    let Body::Other { mut fields, .. } = cold.to_body() else {
        panic!()
    };
    assert!(fields.iter().all(|(id, _)| *id != 5));
    fields.push((5, 9u32.to_le_bytes().to_vec()));
    let body = Body::Other {
        record_type: record_type::TIER_MOVE,
        skippable: false,
        fields,
    };
    assert_eq!(
        CopyVerified::from_body(&body).unwrap(),
        Err(RecordError::Invalid("a restatement on a copy not deep"))
    );
    cold.tier = Tier::Deep;
    let Body::Other { fields, .. } = cold.to_body() else {
        panic!()
    };
    assert!(fields.iter().any(|(id, _)| *id == 5));
}

#[test]
fn a_block_of_type_0x27_is_decoded_and_encoded_strictly() {
    let b = raw(
        record_type::TIER_MOVE,
        0,
        &[(1, vec![1; 12]), (300, vec![2])],
    );
    assert!(matches!(decode_block(&b), Err(RecordError::Unsupported(_))));
    let b = raw(record_type::TIER_MOVE, 0, &[(1, vec![1; 12])]);
    assert!(matches!(decode_block(&b), Err(RecordError::Invalid(_))));
    let r = Record::new(
        3,
        0,
        T0,
        Body::Other {
            record_type: record_type::TIER_MOVE,
            skippable: false,
            fields: vec![(2, vec![3])],
        },
    );
    assert!(r.encode().is_err());
}

#[test]
fn a_restore_record_is_checked_when_read_and_when_written() {
    let b = raw(record_type::RESTORE, 0, &[(1, vec![0; 12])]);
    assert!(matches!(decode_block(&b), Err(RecordError::Invalid(_))));
    let b = raw(record_type::RESTORE, 0, &[(40, vec![])]);
    assert_eq!(
        decode_block(&b),
        Err(RecordError::Unsupported(Element::Field {
            entry_type: record_type::RESTORE,
            field: 40
        }))
    );
    let bad = Record::new(
        2,
        1,
        T0,
        Body::Other {
            record_type: record_type::RESTORE,
            skippable: false,
            fields: vec![(1, vec![0; 12])],
        },
    );
    assert!(matches!(bad.encode(), Err(EncodeError::Invalid(_))));
}

proptest! {
    #[test]
    fn a_restore_record_round_trips_through_a_manifest_block(r in restore_record(), old in proptest::option::of(any::<u64>())) {
        let rec = Record { old_epoch: old, ..Record::new(9, r.generation, T0, r.to_body()) };
        let b = rec.encode().unwrap();
        let back = decode_block(&b).unwrap();
        prop_assert_eq!(&back, &rec);
        prop_assert!(is_canonical(&b));
        prop_assert_eq!(kvik_files::restore::RestoreRecord::from_body(&back.body), Some(Ok(r)));
    }
}

#[test]
fn q650_field_7_writes_a_span_with_no_later_record_as_0_and_only_as_the_last() {
    let rebuild = |gaps: Vec<(u64, Option<u64>)>| {
        Record::new(
            9,
            0,
            T0,
            Body::Rebuild(Rebuild {
                presumed_epoch: 3,
                last_valid_before: 2,
                files_found: 0,
                losses_restated: 0,
                floors: Vec::new(),
                identities_rebuilt: 0,
                gaps,
            }),
        )
    };
    let decode = |r: &Record| {
        let b = r.encode().unwrap();
        let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
        Record::decode(b[0], false, &b[16..16 + len])
    };
    let open = rebuild(vec![(1, Some(2)), (2, None)]);
    let b = open.encode().unwrap();
    assert!(
        b.windows(16)
            .any(|w| w == [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
    );
    assert_eq!(decode(&open).unwrap(), open);
    // Only the last span may have no later record; the check is the decoder's too.
    assert!(rebuild(vec![(2, None), (3, Some(4))]).encode().is_err());
    assert!(rebuild(vec![(2, None), (3, None)]).encode().is_err());
}

/// A record body: the 24-byte prefix, then `fields` as written, each value padded to 4.
fn body_of(epoch: u64, fields: &[(u16, &[u8])]) -> Vec<u8> {
    let mut b = vec![0u8; 24];
    b[..8].copy_from_slice(&epoch.to_le_bytes());
    for (id, v) in fields {
        b.extend_from_slice(&id.to_le_bytes());
        b.extend_from_slice(&(v.len() as u16).to_le_bytes());
        b.extend_from_slice(v);
        b.resize(b.len().div_ceil(4) * 4, 0);
    }
    b
}

/// Q-651: the whole-file decoder keeps a field the type does not repeat at most twice and finds an undefined field
/// in one pass, with the verdict and the error of reading every field.
#[test]
fn a_rejected_record_gives_the_same_error_with_its_fields_kept_at_most_twice() {
    let pos = [0u8; 12];
    let decode =
        |fields: &[(u16, &[u8])]| Record::decode(RECORD_LOST_RANGE, false, &body_of(5, fields));
    let three = [(1u16, &pos[..]), (2, &pos), (2, &pos), (2, &pos), (7, &[1])];
    assert_eq!(
        decode(&three),
        Err(RecordError::Invalid("a field appears twice"))
    );
    let undefined_late = [(2u16, &pos[..]), (2, &pos), (2, &pos), (16, &pos)];
    assert_eq!(
        decode(&undefined_late),
        Err(RecordError::Unsupported(Element::Field {
            entry_type: RECORD_LOST_RANGE,
            field: 16
        }))
    );
    // A field 100 error anywhere comes before an undefined field, as every field is read first.
    let epoch = 7u64.to_le_bytes();
    let both = [(14u16, &pos[..]), (100, &epoch), (100, &epoch)];
    assert_eq!(decode(&both), Err(RecordError::Invalid("field 100 twice")));
    // An acknowledgement's field 2 is not repeated: a third one is the same error as a second.
    let ack = |n: usize| {
        let fields: Vec<(u16, &[u8])> = (0..n).map(|_| (2u16, &epoch[..])).collect();
        Record::decode(
            kvik_files::record::record_type::ACKNOWLEDGEMENT,
            false,
            &body_of(5, &fields),
        )
    };
    assert_eq!(ack(2), Err(RecordError::Invalid("field 2 twice")));
    assert_eq!(ack(5), ack(2));
}

#[test]
fn a_publish_record_refuses_layouts_that_are_not_one_per_compacted_file_in_order() {
    let a = compacted(100, FileClass::Current, (1, 10), &[seg_ref(1)]);
    let b = compacted(101, FileClass::Current, (11, 20), &[seg_ref(1)]);
    let body = |layouts: Vec<_>| {
        Record::new(
            2,
            0,
            T0,
            Body::Publish(Publish {
                left_out: Vec::new(),
                published: vec![a.clone(), b.clone()],
                retired: Vec::new(),
                layouts,
            }),
        )
    };
    assert!(body(vec![layout_of(&a), layout_of(&b)]).encode().is_ok());
    assert!(body(vec![layout_of(&a)]).encode().is_err());
    assert!(body(vec![layout_of(&b), layout_of(&a)]).encode().is_err());
    let mut other_generation = layout_of(&b);
    other_generation.positions = vec![(1, 10)];
    assert!(
        body(vec![layout_of(&a), other_generation])
            .encode()
            .is_err()
    );
}

#[test]
fn an_unknown_type_record_of_type_0x29_is_refused_as_an_invalid_residence_record() {
    let r = Record::new(
        1,
        0,
        T0,
        Body::Other {
            record_type: 0x29,
            skippable: true,
            fields: vec![],
        },
    );
    let e = r
        .encode()
        .expect_err("type 0x29 is the residence record, never an unknown type");
    assert!(e.to_string().contains("residence"), "{e}");
}

/// format.md, Canonical writing: a record of an unknown skippable type keeps its fields in their order, field 100
/// before the first higher id.
#[test]
fn an_unknown_skippable_record_keeps_its_field_order_past_a_field_above_100() {
    let fields = vec![(1, vec![1]), (101, vec![2]), (4, vec![3]), (0, vec![])];
    let mut r = Record::new(
        2,
        0,
        0,
        Body::Other {
            record_type: 0x50,
            skippable: true,
            fields,
        },
    );
    r.old_epoch = Some(7);
    let b = r.encode().unwrap();
    let want = [
        (1, vec![1]),
        (100, 7u64.to_le_bytes().to_vec()),
        (101, vec![2]),
        (4, vec![3]),
        (0, vec![]),
    ];
    assert_eq!(b, raw(0x50, FLAG_SKIPPABLE, &want));
    assert_eq!(decode_block(&b).unwrap(), r);
}
