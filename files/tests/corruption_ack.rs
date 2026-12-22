//! File-scoped lost ranges, acknowledgements naming corruptions seen, and `Damaged` (`format.md` A.14, Q-7023 to Q-7037).

mod support;

use kvik_files::catalogue::{Catalogue, CatalogueError};
use kvik_files::corruption::Corruption;
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{
    AckedLoss, Acknowledgement, Body, OUTCOME_OPERATOR, OUTCOME_READS_CLEAN, Publish, Record,
    RecordError, record_type,
};
use kvik_log::block::FLAG_SKIPPABLE;
use kvik_log::manifest::{LossCause, LostRange};
use support::*;

fn a() -> FileDescription {
    compacted(100, FileClass::Current, (1, 10), &[seg_ref(1)])
}

fn b() -> FileDescription {
    compacted(101, FileClass::Current, (1, 10), &[seg_ref(1)])
}

/// Segment 1 (1..=10) and a run of two files over it, each holding all ten positions as far as it goes.
fn base() -> Vec<Record> {
    let lay = |d: &FileDescription| {
        let mut l = layout_of(d);
        l.run_id = 100;
        l.run_count = 2;
        l
    };
    vec![
        Record::new(1, 0, T0, Body::Sealed(vec![segment(1, 1, 10)])),
        Record::new(
            2,
            0,
            T0,
            Body::Publish(Publish {
                left_out: Vec::new(),
                published: vec![a(), b()],
                layouts: vec![lay(&a()), lay(&b())],
                retired: vec![],
            }),
        ),
    ]
}

fn quarantine(epoch: u64, d: FileDescription) -> Record {
    let q = Quarantine {
        file: d,
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    Record::new(epoch, 0, T0, q.to_body())
}

fn file_lost(identity: u64, d: &FileDescription, positions: u64, extends: bool) -> LostRange {
    let ((_, first), (_, last)) = d.range.unwrap();
    LostRange {
        positions: Some(positions),
        file_id: d.file_id,
        ..lost(identity, first, last, LossCause::Corruption, extends)
    }
}

fn finding(d: &FileDescription, epoch: u64) -> Corruption {
    Corruption::File {
        file: d.file_ref(),
        epoch,
    }
}

fn ack(epoch: u64, losses: Vec<AckedLoss>, seen: Vec<Corruption>) -> Record {
    Record::new(
        epoch,
        0,
        T0,
        Body::Acknowledgement(Acknowledgement {
            losses,
            outcome: Some(OUTCOME_OPERATOR),
            seen,
            ..Default::default()
        }),
    )
}

fn replay(extra: Vec<Record>) -> Catalogue {
    Catalogue::replay(&[base(), extra].concat()).unwrap()
}

fn decode_block(b: &[u8]) -> Result<Record, RecordError> {
    let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    Record::decode(b[0], b[1] & FLAG_SKIPPABLE != 0, &b[16..16 + len])
}

/// Q-12977: both parsers refuse such a record by version, so none is written.
#[test]
fn an_acknowledgement_seeing_a_file_of_an_undefined_kind_does_not_encode() {
    let seeing = |kind| {
        let file = FileRef { kind, file_id: 100 };
        ack(3, vec![], vec![Corruption::File { file, epoch: 2 }]).encode()
    };
    for defined in [kind::LOG_SEGMENT, kind::COMPACTED] {
        assert!(seeing(defined).is_ok());
    }
    for undefined in [0, 3, 255] {
        assert!(seeing(undefined).is_err(), "{undefined}");
    }
}

#[test]
fn a_second_file_lost_under_an_acknowledged_identity_degrades_again() {
    let first = vec![
        quarantine(3, a()),
        Record::new(4, 0, T0, Body::LostRange(file_lost(1, &a(), 10, false))),
        ack(5, vec![], vec![finding(&a(), 3)]),
    ];
    assert!(replay(first.clone()).loss((0, 1)).unwrap().acknowledged);
    let c = replay(
        [
            first,
            vec![
                quarantine(6, b()),
                Record::new(7, 0, T0, Body::LostRange(file_lost(1, &b(), 10, true))),
            ],
        ]
        .concat(),
    );
    let l = c.loss((0, 1)).unwrap();
    assert_eq!(l.files.len(), 2);
    assert!(!l.acknowledged);
}

#[test]
fn a_file_lost_inside_an_acknowledged_log_loss_degrades_again() {
    let range = AckedLoss {
        identity: (0, 1),
        first: (0, 1),
        last: (0, 10),
    };
    let log = vec![
        Record::new(
            3,
            0,
            T0,
            Body::LostRange(lost(1, 1, 10, LossCause::Corruption, false)),
        ),
        ack(4, vec![range], vec![]),
    ];
    assert!(replay(log.clone()).loss((0, 1)).unwrap().acknowledged);
    let c = replay(
        [
            log,
            vec![
                quarantine(5, a()),
                Record::new(6, 0, T0, Body::LostRange(file_lost(1, &a(), 10, true))),
            ],
        ]
        .concat(),
    );
    assert!(!c.loss((0, 1)).unwrap().acknowledged);
}

#[test]
fn a_file_loss_over_a_log_loss_keeps_both_extents() {
    let c = replay(vec![
        Record::new(
            3,
            0,
            T0,
            Body::LostRange(lost(5, 5, 6, LossCause::Corruption, false)),
        ),
        quarantine(4, a()),
        Record::new(5, 0, T0, Body::LostRange(file_lost(5, &a(), 10, true))),
    ]);
    let l = c.loss((0, 5)).unwrap();
    let log = l.log.as_ref().unwrap();
    assert_eq!((log.first, log.last), ((0, 5), (0, 6)));
    assert_eq!(l.files[0].file, a().file_ref());
    assert_eq!(l.extent(), ((0, 1), (0, 10)));
    assert_eq!(c.loss_holding((0, 2)), None);
}

#[test]
fn a_loss_is_never_acknowledged_by_an_acknowledgement_that_precedes_its_record() {
    let c = replay(vec![
        quarantine(3, a()),
        ack(4, vec![], vec![finding(&a(), 3)]),
        quarantine(5, a()),
        Record::new(6, 0, T0, Body::LostRange(file_lost(1, &a(), 10, false))),
    ]);
    let l = c.loss((0, 1)).unwrap();
    assert_eq!(l.files[0].finding, finding(&a(), 5));
    assert!(!l.acknowledged);
    let c = replay(vec![
        quarantine(3, a()),
        ack(4, vec![], vec![finding(&a(), 3)]),
        quarantine(5, a()),
        Record::new(6, 0, T0, Body::LostRange(file_lost(1, &a(), 10, false))),
        ack(7, vec![], vec![finding(&a(), 5)]),
    ]);
    assert!(c.loss((0, 1)).unwrap().acknowledged);
}

#[test]
fn a_publish_that_retires_a_lost_file_is_refused_input_lost() {
    let mut c = replay(vec![
        quarantine(3, a()),
        Record::new(4, 0, T0, Body::LostRange(file_lost(1, &a(), 10, false))),
    ]);
    let out = compacted(200, FileClass::Current, (1, 10), &[seg_ref(1)]);
    let r = Record::new(
        5,
        0,
        T0,
        Body::Publish(Publish {
            left_out: Vec::new(),
            layouts: vec![layout_of(&out)],
            published: vec![out],
            retired: vec![a()],
        }),
    );
    assert_eq!(c.apply(&r), Err(CatalogueError::InputLost(a().file_ref())));
}

#[test]
fn a_retire_only_record_of_a_lost_file_is_accepted() {
    let mut c = replay(vec![
        quarantine(3, a()),
        Record::new(4, 0, T0, Body::LostRange(file_lost(1, &a(), 10, false))),
    ]);
    let r = Record::new(
        5,
        0,
        T0,
        Body::Publish(Publish {
            retired: vec![a()],
            ..Publish::default()
        }),
    );
    c.apply(&r).unwrap();
    assert!(!c.file(a().file_ref()).unwrap().is_live());
}

#[test]
fn a_repeated_file_scoped_record_is_counted_once() {
    let c = replay(vec![
        quarantine(3, a()),
        Record::new(4, 0, T0, Body::LostRange(file_lost(1, &a(), 10, false))),
        Record::new(5, 0, T0, Body::LostRange(file_lost(1, &a(), 10, true))),
    ]);
    assert_eq!(c.loss((0, 1)).unwrap().files.len(), 1);
    assert_eq!(c.lost_files().count(), 1);
    assert_eq!(c.lost_file_positions(0), 10);
    assert_eq!(c.lost_file_positions(1), 0);
    let two = replay(vec![
        quarantine(3, a()),
        Record::new(4, 0, T0, Body::LostRange(file_lost(1, &a(), 10, false))),
        Record::new(5, 0, T0, Body::LostRange(file_lost(2, &a(), 10, false))),
    ]);
    assert_eq!(two.lost_files().count(), 1, "one file under two identities");
}

#[test]
fn a_cleared_finding_does_not_quarantine_after_a_restart() {
    let clean = Record::new(
        4,
        0,
        T0,
        Body::Acknowledgement(Acknowledgement {
            outcome: Some(OUTCOME_READS_CLEAN),
            seen: vec![finding(&a(), 3)],
            ..Default::default()
        }),
    );
    let c = replay(vec![quarantine(3, a()), clean.clone()]);
    assert!(!c.quarantined().contains_key(&a().file_ref()));
    assert!(!Damaged::of([], &c).contains(&a().file_ref()));
    assert_eq!(c.findings().count(), 1);
    assert!(c.seen().contains(&finding(&a(), 3)));
    let again = replay(vec![quarantine(3, a()), clean, quarantine(5, a())]);
    assert_eq!(again.quarantined().get(&a().file_ref()), Some(&5));
    assert!(Damaged::of([], &again).contains(&a().file_ref()));
    let operator = Record::new(
        4,
        0,
        T0,
        Body::Acknowledgement(Acknowledgement {
            outcome: Some(OUTCOME_OPERATOR),
            seen: vec![finding(&a(), 3)],
            ..Default::default()
        }),
    );
    let c = replay(vec![quarantine(3, a()), operator]);
    assert_eq!(
        c.quarantined().get(&a().file_ref()),
        Some(&3),
        "an operator outcome clears nothing"
    );
}

#[test]
fn damaged_of_no_marks_holds_every_quarantined_file() {
    let c = replay(vec![quarantine(3, a())]);
    let d = Damaged::of([], &c);
    assert!(d.contains(&a().file_ref()));
    assert!(!d.contains(&b().file_ref()));
    let marked = Damaged::of([b().file_ref()], &c);
    assert_eq!(marked.iter().count(), 2);
}

#[test]
fn a_file_scoped_lost_range_and_an_acknowledgement_with_findings_round_trip() {
    let bodies = [
        Body::LostRange(file_lost(1, &a(), 10, false)),
        Body::Acknowledgement(Acknowledgement {
            losses: vec![AckedLoss {
                identity: (0, 1),
                first: (0, 1),
                last: (0, 10),
            }],
            outcome: Some(OUTCOME_OPERATOR),
            seen: vec![
                finding(&a(), 3),
                Corruption::Loss((0, 1)),
                Corruption::Record(2),
            ],
            ..Default::default()
        }),
        Body::Acknowledgement(Acknowledgement {
            outcome: Some(OUTCOME_READS_CLEAN),
            seen: vec![finding(&a(), 3)],
            ..Default::default()
        }),
    ];
    for body in bodies {
        let r = Record::new(9, 0, T0, body);
        let block = r.encode().unwrap();
        assert!(kvik_files::record::is_canonical(&block));
        assert_eq!(decode_block(&block).unwrap(), r);
    }
}

fn fields_of(body: Body) -> Vec<(u16, Vec<u8>)> {
    let block = Record::new(9, 0, T0, body).encode().unwrap();
    let len = u32::from_le_bytes(block[4..8].try_into().unwrap()) as usize;
    let list = &block[16 + 24..16 + len];
    let mut out = Vec::new();
    let mut at = 0;
    while at + 4 <= list.len() {
        let id = u16::from_le_bytes([list[at], list[at + 1]]);
        let n = u16::from_le_bytes([list[at + 2], list[at + 3]]) as usize;
        out.push((id, list[at + 4..at + 4 + n].to_vec()));
        at = (at + 4 + n).div_ceil(4) * 4;
    }
    out
}

fn decode_fields(t: u8, fields: &[(u16, Vec<u8>)]) -> Result<Record, RecordError> {
    let mut body = Record::new(9, 0, T0, Body::Empty).encode().unwrap()[16..16 + 24].to_vec();
    for (id, v) in fields {
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&(v.len() as u16).to_le_bytes());
        body.extend_from_slice(v);
        body.resize(body.len().div_ceil(4) * 4, 0);
    }
    Record::decode(t, false, &body)
}

/// Since roadmap 8.5c outcomes 1 and 2 and field 4 are decoded: misused, they make the record invalid, never a version
/// refusal (`format.md` A.14).
#[test]
fn acknowledgement_outcomes_1_and_2_and_field_4_misused_are_invalid_not_unsupported() {
    let base = fields_of(Body::Acknowledgement(Acknowledgement {
        seen: vec![Corruption::Record(2)],
        ..Default::default()
    }));
    for extra in [
        (3u16, vec![1u8]),
        (3, vec![2]),
        (4, 7u64.to_le_bytes().to_vec()),
    ] {
        let mut f = base.clone();
        f.push(extra.clone());
        f.sort_by_key(|x| x.0);
        assert!(
            matches!(
                decode_fields(record_type::ACKNOWLEDGEMENT, &f),
                Err(RecordError::Invalid(_))
            ),
            "{extra:?} not invalid"
        );
    }
}

#[test]
fn an_outcome_4_record_with_a_loss_or_two_findings_is_refused() {
    let loss = AckedLoss {
        identity: (0, 1),
        first: (0, 1),
        last: (0, 2),
    };
    for x in [
        Acknowledgement {
            losses: vec![loss],
            outcome: Some(OUTCOME_READS_CLEAN),
            seen: vec![finding(&a(), 3)],
            ..Default::default()
        },
        Acknowledgement {
            outcome: Some(OUTCOME_READS_CLEAN),
            seen: vec![finding(&a(), 3), finding(&b(), 3)],
            ..Default::default()
        },
        Acknowledgement {
            outcome: Some(OUTCOME_READS_CLEAN),
            seen: vec![Corruption::Loss((0, 1))],
            ..Default::default()
        },
        Acknowledgement {
            rebuild: Some(4),
            outcome: Some(OUTCOME_READS_CLEAN),
            seen: vec![finding(&a(), 3)],
            ..Default::default()
        },
    ] {
        assert!(
            Record::new(9, 0, T0, Body::Acknowledgement(x.clone()))
                .encode()
                .is_err()
        );
        let mut f: Vec<(u16, Vec<u8>)> = Vec::new();
        {
            f.extend(
                x.losses
                    .iter()
                    .map(|_| (1u16, [&[0u8; 12][..], &[0u8; 12], &[0u8; 12]].concat())),
            );
            f.extend(x.rebuild.map(|e| (2u16, e.to_le_bytes().to_vec())));
            f.push((3, vec![OUTCOME_READS_CLEAN]));
            f.extend(x.seen.iter().map(|c| (5u16, c.encode().to_vec())));
        }
        assert!(decode_fields(record_type::ACKNOWLEDGEMENT, &f).is_err());
    }
}

#[test]
fn the_files_parser_refuses_an_undefined_critical_lost_range_field_and_a_lone_field_14() {
    let f = fields_of(Body::LostRange(file_lost(1, &a(), 10, false)));
    let mut undefined = f.clone();
    undefined.push((16, vec![0]));
    assert!(matches!(
        decode_fields(record_type::LOST_RANGE, &undefined),
        Err(RecordError::Unsupported(_))
    ));
    let lone: Vec<_> = f.iter().filter(|x| x.0 != 15).cloned().collect();
    assert!(matches!(
        decode_fields(record_type::LOST_RANGE, &lone),
        Err(RecordError::Invalid(_))
    ));
    let mut scope = f;
    scope.iter_mut().find(|x| x.0 == 14).unwrap().1 = vec![1];
    assert!(matches!(
        decode_fields(record_type::LOST_RANGE, &scope),
        Err(RecordError::Unsupported(_))
    ));
}

#[test]
fn a_file_scoped_record_names_a_compacted_file_not_a_segment() {
    let c = replay(vec![
        quarantine(3, a()),
        Record::new(4, 0, T0, Body::LostRange(file_lost(1, &a(), 10, false))),
    ]);
    assert!(c.is_lost_file(a().file_ref()));
    assert!(!c.is_lost_file(FileRef {
        kind: 1,
        file_id: a().file_id
    }));
    assert_eq!(c.id_floor(1), 1);
}

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// The vectors `docs/format-check.md` lists for fields 14 and 15 of `0x23` and 3 and 5 of `0x24`.
#[test]
fn the_new_fields_match_their_spec_vectors() {
    let l = fields_of(Body::LostRange(file_lost(1, &a(), 10, false)));
    assert_eq!(
        l[l.len() - 2..],
        [(14, hex("02")), (15, hex("0a00000000000000"))]
    );
    let k = fields_of(Body::Acknowledgement(Acknowledgement {
        outcome: Some(OUTCOME_OPERATOR),
        seen: vec![
            Corruption::File {
                file: FileRef {
                    kind: 2,
                    file_id: 0x0102,
                },
                epoch: 3,
            },
            Corruption::Loss((1, 5)),
        ],
        ..Default::default()
    }));
    assert_eq!(
        k,
        [
            (3, hex("03")),
            (
                5,
                hex("01000000 02000000 0201000000000000 0300000000000000")
            ),
            (
                5,
                hex("02000000 01000000 0500000000000000 0000000000000000")
            ),
        ]
    );
}

/// A manifest of `blocks` after the header: the log parser's records and the files parser's, or their errors.
type Losses = Vec<Option<LostRange>>;
type Fields = Vec<(u16, Vec<u8>)>;

fn both_parsers(blocks: &[Vec<u8>]) -> (Result<Losses, ()>, Result<Losses, bool>) {
    let mut bytes = manifest_bytes(&[]);
    for b in blocks {
        bytes.extend_from_slice(b);
    }
    let log = kvik_log::manifest::read_manifest(&bytes, &STORE_ID)
        .map(|m| m.records.iter().map(|r| r.lost.clone()).collect())
        .map_err(|_| ());
    let files = match kvik_files::image::read(&bytes, &STORE_ID) {
        Ok(img) if img.is_corrupt() => Err(true),
        Ok(img) => Ok(img
            .records()
            .map(|r| match &r.body {
                Body::LostRange(l) => Some(l.clone()),
                _ => None,
            })
            .collect()),
        Err(_) => Err(false),
    };
    (log, files)
}

fn crafted(t: u8, epoch: u64, fields: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut body = Record::new(epoch, 0, T0, Body::Empty).encode().unwrap()[16..16 + 24].to_vec();
    for (id, v) in fields {
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&(v.len() as u16).to_le_bytes());
        body.extend_from_slice(v);
        body.resize(body.len().div_ceil(4) * 4, 0);
    }
    let mut out = Vec::new();
    kvik_log::block::encode_block(t, 0, &body, &mut out).unwrap();
    out
}

#[test]
fn both_parsers_read_one_manifest_with_file_scoped_records() {
    let loss = file_lost(1, &a(), 10, false);
    let ack = Body::Acknowledgement(Acknowledgement {
        outcome: Some(OUTCOME_READS_CLEAN),
        seen: vec![finding(&a(), 3)],
        ..Default::default()
    });
    let blocks = vec![
        Record::new(1, 0, T0, Body::LostRange(loss.clone()))
            .encode()
            .unwrap(),
        Record::new(2, 0, T0, ack).encode().unwrap(),
    ];
    let (log, files) = both_parsers(&blocks);
    assert_eq!(log, Ok(vec![Some(loss.clone()), None]));
    assert_eq!(files, Ok(vec![Some(loss.clone()), None]));

    let lost_fields = fields_of(Body::LostRange(loss));
    let next = Record::new(9, 0, T0, Body::Empty).encode().unwrap();
    let with = |change: &dyn Fn(&mut Fields)| {
        let mut f = lost_fields.clone();
        change(&mut f);
        f.sort_by_key(|x| x.0);
        both_parsers(&[crafted(record_type::LOST_RANGE, 1, &f), next.clone()])
    };
    // A scope other than 2 is refused by both, not corrupt (Q-7300); field 14 without 15 is corrupt to both.
    for scope in [0u8, 1, 3] {
        let (log, files) = with(&|f| {
            f.iter_mut().find(|x| x.0 == 14).unwrap().1 = vec![scope];
        });
        assert_eq!((log, files), (Err(()), Err(false)), "scope {scope}");
    }
    let (log, files) = with(&|f| f.retain(|x| x.0 != 15));
    assert_eq!((log, files), (Err(()), Err(true)), "no field 15");
    // An undefined critical field: refused by both, not corrupt.
    let (log, files) = with(&|f| f.push((16, vec![0])));
    assert_eq!((log, files), (Err(()), Err(false)), "field 16");
    // An ignorable one: read by both.
    let (log, files) = with(&|f| f.push((0x8000, vec![0])));
    assert!(log.is_ok() && log == files.map_err(|_| ()), "field 0x8000");
    // An acknowledgement outcome a later version writes: refused by both, not corrupt (Q-7576).
    let later = crafted(
        record_type::ACKNOWLEDGEMENT,
        1,
        &[
            (3, vec![0xff]),
            (5, Corruption::Record(2).encode().to_vec()),
        ],
    );
    let (log, files) = both_parsers(&[later, next.clone()]);
    assert_eq!(log, Err(()), "outcome 0xff, log parser");
    assert_eq!(files, Err(false), "outcome 0xff, files parser");
}

#[test]
fn the_encoder_refuses_file_scoped_records_this_version_never_writes() {
    let across = LostRange {
        last: (1, 2),
        ..file_lost(1, &a(), 10, false)
    };
    let cause = LostRange {
        cause: LossCause::TruncatedTail,
        ..file_lost(1, &a(), 10, false)
    };
    for l in [across, cause] {
        assert!(Record::new(9, 0, T0, Body::LostRange(l)).encode().is_err());
    }
    let segment = Acknowledgement {
        outcome: Some(OUTCOME_READS_CLEAN),
        seen: vec![Corruption::File {
            file: seg_ref(1),
            epoch: 3,
        }],
        ..Default::default()
    };
    assert!(
        Record::new(9, 0, T0, Body::Acknowledgement(segment))
            .encode()
            .is_err()
    );
}

#[test]
fn damaged_on_hot_is_true_only_for_an_uncleared_reason_one_finding() {
    let with = |reason| {
        Record::new(
            3,
            0,
            T0,
            Quarantine {
                file: a(),
                reason,
                copy_tried: CopyTried::None,
            }
            .to_body(),
        )
    };
    for r in [
        Reason::DamagedOnCold,
        Reason::DamagedInDeep,
        Reason::LostInBucket,
    ] {
        let c = replay(vec![with(r)]);
        assert!(c.quarantined().contains_key(&a().file_ref()));
        assert!(!c.damaged_on_hot(a().file_ref()), "{r:?}");
    }
    let c = replay(vec![with(Reason::LostInBucket), quarantine(4, a())]);
    assert!(c.damaged_on_hot(a().file_ref()));
    assert!(!c.damaged_on_hot(b().file_ref()));
    let clean = |seen| {
        Record::new(
            5,
            0,
            T0,
            Body::Acknowledgement(Acknowledgement {
                outcome: Some(OUTCOME_READS_CLEAN),
                seen,
                ..Default::default()
            }),
        )
    };
    let c = replay(vec![
        with(Reason::LostInBucket),
        quarantine(4, a()),
        clean(vec![finding(&a(), 4)]),
    ]);
    assert!(
        c.quarantined().contains_key(&a().file_ref()),
        "the bucket finding stands"
    );
    assert!(!c.damaged_on_hot(a().file_ref()));
}
