//! The local cold tier's records (`format.md` A.14 `0x27` tier 2, `0x29` values 2 and 3, `0x2A` TIER GONE): the byte,
//! golden vector, round trips, every refusal by name, what an older parser does, and the catalogue fold against a
//! model.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

use kvik_files::catalogue::{Catalogue, CatalogueError, Tier};
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::image::read;
use kvik_files::record::{Body, Publish, Record, RecordError, is_canonical, record_type};
use kvik_files::residence::{
    RELEASED_DEEP, RELEASED_NO_COPY, RESIDES_COLD, RESIDES_HOT, Residence,
};
use kvik_files::tier::{CopyVerified, DeepCopy, TierGone};
use kvik_log::Element;
use kvik_log::block::FLAG_SKIPPABLE;
use kvik_log::manifest::read_manifest;
use proptest::prelude::*;
use support::*;

fn decode_block(b: &[u8]) -> Result<Record, RecordError> {
    let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    Record::decode(b[0], b[1] & FLAG_SKIPPABLE != 0, &b[16..16 + len])
}

fn cold_copy(d: &FileDescription) -> Body {
    CopyVerified {
        file: d.clone(),
        tier: Tier::Cold,
        copy: DeepCopy {
            size: 4096,
            sha256: d.hash,
            restatement: 0,
        },
    }
    .to_body()
}

fn moved(files: &[FileDescription], residence: u8) -> Body {
    Residence {
        segments: files.to_vec(),
        residence,
    }
    .to_body()
}

fn gone(through: u64) -> Body {
    TierGone {
        tier: Tier::Cold,
        store_id: STORE_ID,
        through,
    }
    .to_body()
}

fn comp5() -> FileDescription {
    compacted(5, FileClass::Current, (1, 9), &[seg_ref(1)])
}

/// Segments 1 and 2 sealed; compacted file 5 over segment 1; both copied to cold and moved; file 5 returned to hot;
/// cold declared gone.
fn cold_tier_records() -> Vec<Record> {
    let bodies = vec![
        Body::Sealed(vec![segment(1, 1, 9), segment(2, 10, 19)]),
        Body::Publish(Publish {
            published: vec![comp5()],
            layouts: vec![layout_of(&comp5())],
            ..Publish::default()
        }),
        cold_copy(&segment(2, 10, 19)),
        cold_copy(&comp5()),
        moved(&[segment(2, 10, 19), comp5()], RESIDES_COLD),
        moved(&[comp5()], RESIDES_HOT),
        gone(6),
    ];
    bodies
        .into_iter()
        .zip(1u64..)
        .map(|(b, e)| Record::new(e, 0, T0 + e as i64, b))
        .collect()
}

fn golden_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/cold-tier.manifest")
}

#[test]
fn tier_gone_is_record_type_0x2a_and_not_skippable() {
    assert_eq!(record_type::TIER_GONE, 0x2A);
    assert_eq!(kvik_log::manifest::RECORD_TIER_GONE, 0x2A);
    let b = Record::new(9, 0, T0, gone(8)).encode().unwrap();
    assert_eq!((b[0], b[1] & FLAG_SKIPPABLE), (0x2A, 0));
    let golden = fs::read(golden_path()).unwrap();
    let img = read(&golden, &STORE_ID).unwrap();
    let last = img.records.last().unwrap();
    assert_eq!(golden[last.offset as usize], 0x2A);
}

#[test]
fn the_cold_tier_golden_file_is_what_the_generator_writes_and_folds_as_it_shows() {
    let records = cold_tier_records();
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
    let log = read_manifest(&bytes, &STORE_ID).unwrap();
    assert_eq!(log.records.len(), records.len());
    let c = Catalogue::replay(&records).unwrap();
    let seg2 = c.file(seg_ref(2)).unwrap();
    assert_eq!(
        (seg2.tier, seg2.verified.contains(&Tier::Cold)),
        (Tier::Cold, false)
    );
    let f5 = c.file(comp_ref(5)).unwrap();
    assert_eq!(
        (f5.tier, f5.verified.contains(&Tier::Cold)),
        (Tier::Hot, false)
    );
    assert_eq!(
        c.quarantined().keys().copied().collect::<Vec<_>>(),
        vec![seg_ref(2)]
    );
    assert_eq!(c.found_at(7), Some(T0 + 7));
}

/// The parser before this format change defines `0x29` fields 1 and 2: a move names its files in a field it does not
/// define, so it refuses a move by version; a release keeps to the fields it defines.
#[test]
fn a_move_names_its_files_in_a_field_the_format_before_did_not_define() {
    let older_fields: &[u16] = &[1, 2];
    for r in cold_tier_records() {
        let b = r.encode().unwrap();
        assert_eq!(b[1] & FLAG_SKIPPABLE, 0);
        let Body::Other {
            record_type: t,
            fields,
            ..
        } = &r.body
        else {
            continue;
        };
        let undefined = fields
            .iter()
            .map(|(id, _)| *id)
            .find(|id| *id < 0x8000 && !older_fields.contains(id));
        match *t {
            record_type::RESIDENCE => assert_eq!(undefined, Some(3)),
            record_type::TIER_GONE | record_type::TIER_MOVE => {}
            other => panic!("unexpected record type {other:#x}"),
        }
    }
    let Body::Other { fields, .. } = moved(&[segment(1, 1, 9)], RELEASED_NO_COPY) else {
        unreachable!()
    };
    assert!(fields.iter().all(|(id, _)| older_fields.contains(id)));
}

/// A parser that defines `0x29` fields 1 to 3 refuses a release under a backup by version: residence 4 names its
/// segments in field 4, which it does not define (Q-12345).
#[test]
fn a_release_under_a_backup_names_its_segments_in_a_field_the_format_before_did_not_define() {
    let older_fields: &[u16] = &[1, 2, 3];
    let Body::Other { fields, .. } = moved(&[segment(1, 1, 9)], RELEASED_DEEP) else {
        unreachable!()
    };
    let undefined = fields
        .iter()
        .map(|(id, _)| *id)
        .find(|id| *id < 0x8000 && !older_fields.contains(id));
    assert_eq!(undefined, Some(4));
}

fn residence_of(fields: Vec<(u16, Vec<u8>)>) -> Option<Result<Residence, RecordError>> {
    Residence::from_body(&Body::Other {
        record_type: record_type::RESIDENCE,
        skippable: false,
        fields,
    })
}

fn invalid(r: Option<Result<impl std::fmt::Debug, RecordError>>, why: &str) {
    match r {
        Some(Err(RecordError::Invalid(w))) => assert_eq!(w, why),
        other => panic!("expected invalid ({why}), got {other:?}"),
    }
}

#[test]
fn a_residence_of_value_5_is_refused_as_out_of_range() {
    invalid(
        residence_of(vec![(2, vec![5]), (3, segment(1, 1, 9).encode())]),
        "a residence out of range",
    );
}

#[test]
fn a_move_naming_its_files_in_field_1_is_refused() {
    invalid(
        residence_of(vec![
            (1, segment(1, 1, 9).encode()),
            (2, vec![RESIDES_COLD]),
        ]),
        "a residence record naming its files in the other value's field",
    );
}

#[test]
fn a_release_naming_its_segments_in_field_3_is_refused() {
    invalid(
        residence_of(vec![
            (2, vec![RELEASED_NO_COPY]),
            (3, segment(1, 1, 9).encode()),
        ]),
        "a residence record naming its files in the other value's field",
    );
}

#[test]
fn a_move_with_files_in_both_fields_is_refused() {
    invalid(
        residence_of(vec![
            (1, segment(1, 1, 9).encode()),
            (2, vec![RESIDES_HOT]),
            (3, segment(2, 10, 19).encode()),
        ]),
        "a residence record naming its files in the other value's field",
    );
}

#[test]
fn a_move_naming_no_file_is_refused() {
    invalid(
        residence_of(vec![(2, vec![RESIDES_COLD])]),
        "a residence record names no segment",
    );
}

#[test]
fn a_moved_file_of_an_unknown_kind_is_refused() {
    let mut d = segment(9, 1, 2);
    d.kind = 3;
    invalid(
        residence_of(vec![(2, vec![RESIDES_COLD]), (3, d.encode())]),
        "a file kind a record may not name",
    );
}

#[test]
fn moved_files_out_of_kind_and_id_order_are_refused() {
    let why = "moved files not in ascending order of kind and id";
    invalid(
        residence_of(vec![
            (2, vec![RESIDES_COLD]),
            (3, comp5().encode()),
            (3, segment(9, 1, 9).encode()),
        ]),
        why,
    );
    invalid(
        residence_of(vec![
            (2, vec![RESIDES_COLD]),
            (3, segment(2, 1, 9).encode()),
            (3, segment(2, 1, 9).encode()),
        ]),
        why,
    );
}

#[test]
fn moved_segments_of_several_generations_are_accepted() {
    let mut later = segment(1, 1, 9);
    later.generation = 1;
    let r = residence_of(vec![
        (2, vec![RESIDES_COLD]),
        (3, segment(4, 1, 9).encode()),
        (3, later.encode()),
    ]);
    assert!(
        matches!(r, Some(Err(_))),
        "file id 1 after 4 is out of order"
    );
    let r = residence_of(vec![
        (2, vec![RESIDES_COLD]),
        (3, later.encode()),
        (3, segment(4, 1, 9).encode()),
        (3, comp5().encode()),
    ]);
    assert_eq!(r.unwrap().unwrap().segments.len(), 3);
}

#[test]
fn a_residence_field_5_is_unsupported_by_version() {
    assert_eq!(
        residence_of(vec![(2, vec![RESIDES_COLD]), (5, vec![0])]),
        Some(Err(RecordError::Unsupported(Element::Field {
            entry_type: record_type::RESIDENCE,
            field: 5
        })))
    );
}

fn gone_of(fields: Vec<(u16, Vec<u8>)>) -> Option<Result<TierGone, RecordError>> {
    TierGone::from_body(&Body::Other {
        record_type: record_type::TIER_GONE,
        skippable: false,
        fields,
    })
}

fn gone_fields() -> Vec<(u16, Vec<u8>)> {
    let Body::Other { fields, .. } = gone(6) else {
        unreachable!()
    };
    fields
}

#[test]
fn a_tier_gone_record_of_hot_or_deep_is_refused() {
    for t in [1u8, 3, 0] {
        let mut f = gone_fields();
        f[0].1 = vec![t];
        invalid(gone_of(f), "a gone tier other than cold");
    }
}

#[test]
fn a_tier_gone_record_with_a_field_of_the_wrong_width_is_refused() {
    for (i, v, why) in [
        (0, vec![2, 2], "a tier not 1 byte"),
        (1, vec![3; 15], "a store id not 16 bytes"),
        (2, vec![0; 7], "an epoch not 8 bytes"),
    ] {
        let mut f = gone_fields();
        f[i].1 = v;
        invalid(gone_of(f), why);
    }
}

#[test]
fn a_tier_gone_record_missing_or_repeating_a_field_is_refused() {
    for i in 0..3 {
        let mut f = gone_fields();
        f.remove(i);
        invalid(gone_of(f), "a required field is missing");
        let mut f = gone_fields();
        f.push(f[i].clone());
        invalid(gone_of(f), "a field appears twice");
    }
}

#[test]
fn a_tier_gone_field_4_is_unsupported_and_field_0x8000_ignored() {
    let mut f = gone_fields();
    f.push((4, vec![]));
    assert_eq!(
        gone_of(f),
        Some(Err(RecordError::Unsupported(Element::Field {
            entry_type: record_type::TIER_GONE,
            field: 4
        })))
    );
    let mut f = gone_fields();
    f.push((0x8000, vec![1]));
    assert!(gone_of(f).unwrap().is_ok());
}

#[test]
fn an_invalid_tier_gone_record_is_refused_when_read_and_when_written() {
    let mut f = gone_fields();
    f[0].1 = vec![3];
    let bad = Record::new(
        2,
        0,
        T0,
        Body::Other {
            record_type: record_type::TIER_GONE,
            skippable: false,
            fields: f,
        },
    );
    assert!(bad.encode().is_err());
    let mut body = vec![0u8; 24];
    body[..8].copy_from_slice(&2u64.to_le_bytes());
    for (id, v) in [(1u16, vec![3u8]), (2, vec![3; 16]), (3, vec![0; 8])] {
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&(v.len() as u16).to_le_bytes());
        body.extend_from_slice(&v);
        body.resize(body.len().div_ceil(4) * 4, 0);
    }
    assert_eq!(
        Record::decode(record_type::TIER_GONE, false, &body),
        Err(RecordError::Unsupported(Element::FieldValue {
            entry_type: record_type::TIER_GONE,
            field: 1,
            value: 3
        }))
    );
    body[28] = 2;
    assert!(Record::decode(record_type::TIER_GONE, false, &body).is_ok());
}

fn base() -> Vec<Record> {
    cold_tier_records()[..2].to_vec()
}

fn refused(records: &[Record], why: &str) {
    let mut c = Catalogue::replay(&records[..records.len() - 1]).unwrap();
    let before = c.clone();
    match c.apply(records.last().unwrap()) {
        Err(CatalogueError::Tier { why: w, .. }) => assert_eq!(w, why),
        other => panic!("expected the tier refusal {why}, got {other:?}"),
    }
    assert_eq!(c, before);
}

fn with(mut rs: Vec<Record>, bodies: Vec<Body>) -> Vec<Record> {
    for b in bodies {
        let e = rs.last().map_or(1, |r| r.epoch + 1);
        rs.push(Record::new(e, 0, T0 + e as i64, b));
    }
    rs
}

#[test]
fn a_cold_copy_whose_hash_is_not_the_files_is_refused() {
    let Body::Other { mut fields, .. } = cold_copy(&comp5()) else {
        unreachable!()
    };
    fields[3].1[0] ^= 1;
    let body = Body::Other {
        record_type: record_type::TIER_MOVE,
        skippable: false,
        fields,
    };
    refused(
        &with(base(), vec![body]),
        "a cold copy whose hash is not the file's",
    );
}

/// A missing listing, cold copy or earlier move may be a record a rebuild lost: the move applies as found (Q-10160).
#[test]
fn a_move_of_an_unknown_file_off_its_tier_or_without_a_cold_copy_is_applied_as_found() {
    for (bodies, f, tier) in [
        (
            vec![moved(&[comp5()], RESIDES_COLD)],
            comp_ref(5),
            Tier::Cold,
        ),
        (
            vec![
                moved(&[segment(8, 30, 39)], RESIDES_COLD),
                Body::Sealed(vec![segment(8, 30, 39)]),
            ],
            seg_ref(8),
            Tier::Cold,
        ),
        (vec![moved(&[comp5()], RESIDES_HOT)], comp_ref(5), Tier::Hot),
        (
            vec![
                cold_copy(&comp5()),
                moved(&[comp5()], RESIDES_COLD),
                moved(&[comp5()], RESIDES_COLD),
            ],
            comp_ref(5),
            Tier::Cold,
        ),
    ] {
        let c = Catalogue::replay(&with(base(), bodies)).unwrap();
        assert_eq!(c.file(f).map_or(Tier::Hot, |e| e.tier), tier);
    }
}

#[test]
fn a_move_of_a_retired_file_is_refused() {
    let retire = Body::Publish(Publish {
        retired: vec![comp5()],
        ..Publish::default()
    });
    refused(
        &with(
            base(),
            vec![cold_copy(&comp5()), retire, moved(&[comp5()], RESIDES_COLD)],
        ),
        "a move of a retired file",
    );
}

#[test]
fn a_move_of_a_released_segment_is_refused() {
    refused(
        &with(
            base(),
            vec![
                cold_copy(&segment(1, 1, 9)),
                moved(&[segment(1, 1, 9)], RELEASED_NO_COPY),
                moved(&[segment(1, 1, 9)], RESIDES_COLD),
            ],
        ),
        "a move of a released segment",
    );
}

#[test]
fn a_tier_gone_record_covering_its_own_epoch_is_refused() {
    let rs = with(base(), vec![gone(3)]);
    refused(&rs, "a tier gone record covering its own epoch or later");
    assert!(Catalogue::replay(&with(base(), vec![gone(2)])).is_ok());
    let mut carried = with(base(), vec![gone(7)]);
    carried.last_mut().unwrap().epoch = 9;
    carried.last_mut().unwrap().old_epoch = Some(5);
    refused(
        &carried,
        "a tier gone record covering its own epoch or later",
    );
}

/// A rebuild clears verified marks, so a carried move to cold is applied as found; residence survives (Q-10002).
#[test]
fn a_carried_move_to_cold_is_applied_without_a_verified_copy() {
    let mut rs = with(base(), vec![moved(&[comp5()], RESIDES_COLD)]);
    rs.last_mut().unwrap().old_epoch = Some(40);
    let c = Catalogue::replay(&rs).unwrap();
    assert_eq!(c.file(comp_ref(5)).unwrap().tier, Tier::Cold);
}

#[test]
fn a_returned_file_keeps_its_verified_cold_copy() {
    let rs = with(
        base(),
        vec![
            cold_copy(&comp5()),
            moved(&[comp5()], RESIDES_COLD),
            moved(&[comp5()], RESIDES_HOT),
            moved(&[comp5()], RESIDES_COLD),
        ],
    );
    let c = Catalogue::replay(&rs).unwrap();
    let e = c.file(comp_ref(5)).unwrap();
    assert_eq!(
        (e.tier, e.verified.contains(&Tier::Cold)),
        (Tier::Cold, true)
    );
}

#[test]
fn tier_gone_damages_only_live_unreleased_files_residing_on_cold() {
    let seg2 = segment(2, 10, 19);
    let rs = with(
        base(),
        vec![
            cold_copy(&segment(1, 1, 9)),
            cold_copy(&seg2),
            cold_copy(&comp5()),
            moved(&[segment(1, 1, 9), seg2.clone()], RESIDES_COLD),
            moved(&[segment(1, 1, 9)], RELEASED_NO_COPY),
            gone(7),
        ],
    );
    let c = Catalogue::replay(&rs).unwrap();
    assert_eq!(
        c.quarantined().keys().copied().collect::<Vec<_>>(),
        vec![seg_ref(2)]
    );
    assert!(c.files().all(|e| !e.verified.contains(&Tier::Cold)));
    assert_eq!(c.file(comp_ref(5)).unwrap().tier, Tier::Hot);
}

#[test]
fn a_carried_tier_gone_record_dates_its_finding_at_its_old_epoch() {
    let seg2 = segment(2, 10, 19);
    let mut rs = with(
        base(),
        vec![
            cold_copy(&seg2),
            moved(std::slice::from_ref(&seg2), RESIDES_COLD),
            gone(4),
        ],
    );
    let last = rs.last_mut().unwrap();
    last.old_epoch = Some(30);
    let c = Catalogue::replay(&rs).unwrap();
    assert_eq!(c.quarantined().get(&seg_ref(2)), Some(&30));
}

fn description_any() -> impl Strategy<Value = FileDescription> {
    prop_oneof![description(kind::LOG_SEGMENT), description(kind::COMPACTED)]
}

fn moves() -> impl Strategy<Value = Residence> {
    (
        proptest::collection::btree_map(
            (
                prop_oneof![Just(kind::LOG_SEGMENT), Just(kind::COMPACTED)],
                any::<u64>(),
            ),
            description_any(),
            1..6,
        ),
        prop_oneof![Just(RESIDES_COLD), Just(RESIDES_HOT)],
    )
        .prop_map(|(m, residence)| Residence {
            segments: m
                .into_iter()
                .map(|((k, id), mut d)| {
                    if d.kind != k {
                        d = FileDescription { kind: k, ..d };
                    }
                    d.file_id = id;
                    d
                })
                .filter_map(|d| FileDescription::decode(&d.encode()).ok())
                .collect(),
            residence,
        })
        .prop_filter_map("a valid file in each kind", |r| {
            (!r.segments.is_empty()).then_some(r)
        })
}

proptest! {
    #[test]
    fn a_move_round_trips_through_its_block(v in moves(), old in proptest::option::of(any::<u64>())) {
        let mut r = Record::new(5, 0, T0, v.to_body());
        r.old_epoch = old;
        let b = r.encode().unwrap();
        prop_assert!(is_canonical(&b));
        prop_assert_eq!(b[1] & FLAG_SKIPPABLE, 0);
        let back = decode_block(&b).unwrap();
        prop_assert_eq!(&back, &r);
        prop_assert_eq!(Residence::from_body(&back.body), Some(Ok(v)));
    }

    #[test]
    fn a_tier_gone_record_round_trips_through_its_block(id in any::<[u8; 16]>(), through in any::<u64>(), old in proptest::option::of(any::<u64>())) {
        let g = TierGone { tier: Tier::Cold, store_id: id, through };
        let mut r = Record::new(through.saturating_add(1), 0, T0, g.to_body());
        r.old_epoch = old;
        let b = r.encode().unwrap();
        prop_assert!(is_canonical(&b));
        let back = decode_block(&b).unwrap();
        prop_assert_eq!(&back, &r);
        prop_assert_eq!(TierGone::from_body(&back.body), Some(Ok(g)));
    }
}

/// One step of a generated history over files 0..5 (segments 1 to 3, compacted 7 and 8).
#[derive(Clone, Debug)]
enum Op {
    Copy(usize),
    Move(BTreeSet<usize>, bool),
    Release(usize),
    Retire(usize),
    Gone,
}

fn universe() -> Vec<FileDescription> {
    vec![
        segment(1, 1, 9),
        segment(2, 10, 19),
        segment(3, 20, 29),
        compacted(7, FileClass::Current, (1, 9), &[seg_ref(1)]),
        compacted(8, FileClass::Revision, (10, 19), &[seg_ref(2)]),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..5usize).prop_map(Op::Copy),
        4 => (proptest::collection::btree_set(0..5usize, 1..4), any::<bool>()).prop_map(|(s, c)| Op::Move(s, c)),
        1 => (0..3usize).prop_map(Op::Release),
        1 => (0..5usize).prop_map(Op::Retire),
        1 => Just(Op::Gone),
    ]
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Model {
    cold: BTreeSet<usize>,
    verified: BTreeSet<usize>,
    released: BTreeSet<usize>,
    retired: BTreeSet<usize>,
    damaged: BTreeSet<usize>,
}

impl Model {
    fn step(&mut self, op: &Op) -> bool {
        match op {
            Op::Copy(f) => {
                self.verified.insert(*f);
            }
            Op::Move(s, to_cold) => {
                let ok = s
                    .iter()
                    .all(|f| !self.retired.contains(f) && !self.released.contains(f));
                if !ok {
                    return false;
                }
                for f in s {
                    if *to_cold {
                        self.cold.insert(*f);
                    } else {
                        self.cold.remove(f);
                    }
                }
            }
            Op::Release(f) => {
                self.released.insert(*f);
            }
            Op::Retire(f) => {
                self.retired.insert(*f);
            }
            Op::Gone => {
                self.verified.clear();
                for f in &self.cold {
                    if !self.retired.contains(f) && !self.released.contains(f) {
                        self.damaged.insert(*f);
                    }
                }
            }
        }
        true
    }

    fn of(c: &Catalogue) -> Self {
        let u = universe();
        let at = |pred: &dyn Fn(FileRef) -> bool| -> BTreeSet<usize> {
            (0..u.len()).filter(|i| pred(u[*i].file_ref())).collect()
        };
        Model {
            cold: at(&|f| c.file(f).unwrap().tier == Tier::Cold),
            verified: at(&|f| c.file(f).unwrap().verified.contains(&Tier::Cold)),
            released: at(&|f| c.released().contains_key(&f)),
            retired: at(&|f| !c.file(f).unwrap().is_live()),
            damaged: at(&|f| c.quarantined().contains_key(&f)),
        }
    }
}

fn body_of(op: &Op, epoch: u64) -> Body {
    let u = universe();
    match op {
        Op::Copy(f) => cold_copy(&u[*f]),
        Op::Move(s, c) => moved(
            &s.iter().map(|i| u[*i].clone()).collect::<Vec<_>>(),
            if *c { RESIDES_COLD } else { RESIDES_HOT },
        ),
        Op::Release(f) => moved(&[u[*f].clone()], RELEASED_NO_COPY),
        Op::Retire(f) => Body::Publish(Publish {
            retired: vec![u[*f].clone()],
            ..Publish::default()
        }),
        Op::Gone => gone(epoch - 1),
    }
}

proptest! {
    #[test]
    fn the_fold_of_tier_records_matches_a_model(ops in proptest::collection::vec(op(), 1..40)) {
        let mut c = Catalogue::replay(&[Record::new(1, 0, T0, Body::Sealed(universe()[..3].to_vec()))]).unwrap();
        c.apply(&Record::new(2, 0, T0, Body::Publish(Publish {
            published: universe()[3..].to_vec(),
            layouts: universe()[3..].iter().map(layout_of).collect(),
            ..Publish::default()
        }))).unwrap();
        let mut m = Model::default();
        let mut damaged_at: BTreeMap<usize, u64> = BTreeMap::new();
        for (op, epoch) in ops.iter().zip(3u64..) {
            let before = c.clone();
            let r = Record::new(epoch, 0, T0, body_of(op, epoch));
            let accepted = c.apply(&r).is_ok();
            prop_assert_eq!(accepted, m.step(op), "{:?}", op);
            if !accepted {
                prop_assert_eq!(&c, &before);
            }
            prop_assert_eq!(&Model::of(&c), &m);
            if accepted && matches!(op, Op::Gone) {
                for f in &m.damaged {
                    if m.cold.contains(f) && !m.retired.contains(f) && !m.released.contains(f) {
                        damaged_at.insert(*f, epoch);
                    }
                }
            }
        }
        for (f, e) in damaged_at {
            prop_assert_eq!(c.quarantined().get(&universe()[f].file_ref()), Some(&e));
        }
    }
}

#[test]
fn a_skippable_record_of_type_0x2a_is_refused_as_an_invalid_tier_gone_record() {
    let r = Record::new(
        1,
        0,
        T0,
        Body::Other {
            record_type: 0x2A,
            skippable: true,
            fields: vec![],
        },
    );
    let e = r
        .encode()
        .expect_err("type 0x2A is TIER GONE, never an unknown type");
    assert!(e.to_string().contains("tier gone"), "{e}");
}
