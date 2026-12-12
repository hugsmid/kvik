//! The quarantine record (`0x26`, `format.md` A.14): its codec, strict decoding and the catalogue's fold of it.

mod support;

use kvik_files::catalogue::{Catalogue, CatalogueError};
use kvik_files::desc::FileClass;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{Body, Record, RecordError, record_type};
use kvik_log::block::FLAG_SKIPPABLE;
use support::*;

fn decode_block(b: &[u8]) -> Result<Record, RecordError> {
    let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    Record::decode(b[0], b[1] & FLAG_SKIPPABLE != 0, &b[16..16 + len])
}

fn q() -> Quarantine {
    Quarantine {
        file: compacted(100, FileClass::Current, (1, 10), &[seg_ref(1)]),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    }
}

fn with_fields(fields: Vec<(u16, Vec<u8>)>) -> Body {
    Body::Other {
        record_type: record_type::QUARANTINE,
        skippable: false,
        fields,
    }
}

#[test]
fn a_quarantine_record_round_trips_through_its_body_and_its_block() {
    for (reason, copy_tried) in [
        (Reason::DamagedOnHot, CopyTried::None),
        (Reason::LostInBucket, CopyTried::Mirror),
        (Reason::DamagedInDeep, CopyTried::Cold),
    ] {
        let v = Quarantine {
            reason,
            copy_tried,
            ..q()
        };
        assert_eq!(Quarantine::from_body(&v.to_body()), Some(Ok(v.clone())));
        let r = Record::new(5, 0, T0, v.to_body());
        let block = r.encode().unwrap();
        let back = decode_block(&block).unwrap();
        assert_eq!(Quarantine::from_body(&back.body), Some(Ok(v)));
    }
    assert_eq!(Quarantine::from_body(&Body::Empty), None);
}

#[test]
fn a_quarantine_record_with_a_field_twice_missing_out_of_range_or_unknown_is_refused() {
    let Body::Other { fields, .. } = q().to_body() else {
        unreachable!()
    };
    let twice = [fields.clone(), vec![(3, vec![0])]].concat();
    let missing = fields[..2].to_vec();
    let mut reason = fields.clone();
    reason[1].1 = vec![5];
    let mut zero = fields.clone();
    zero[1].1 = vec![0];
    let mut copy = fields.clone();
    copy[2].1 = vec![5];
    let mut wide = fields.clone();
    wide[2].1 = vec![0, 0];
    for f in [twice, missing, reason, zero, copy, wide] {
        assert!(matches!(
            Quarantine::from_body(&with_fields(f)),
            Some(Err(RecordError::Invalid(_)))
        ));
    }
    let unknown = [fields.clone(), vec![(4, vec![0])]].concat();
    assert!(matches!(
        Quarantine::from_body(&with_fields(unknown)),
        Some(Err(RecordError::Unsupported(_)))
    ));
    let ignorable = [fields, vec![(0x8000, vec![0])]].concat();
    assert_eq!(
        Quarantine::from_body(&with_fields(ignorable)),
        Some(Ok(q()))
    );
}

#[test]
fn the_catalogue_names_a_quarantined_file_with_its_latest_record_and_refuses_another_description() {
    let v = q();
    let publish = Body::Publish(kvik_files::record::Publish {
        published: vec![v.file.clone()],
        ..Default::default()
    });
    let mut c = Catalogue::replay(&[
        Record::new(1, 0, T0, Body::Sealed(vec![segment(1, 1, 10)])),
        Record::new(2, 0, T0, publish),
        Record::new(3, 0, T0, v.to_body()),
    ])
    .unwrap();
    assert_eq!(c.quarantined().get(&v.file.file_ref()), Some(&3));
    c.apply(&Record::new(4, 0, T0, v.to_body())).unwrap();
    assert_eq!(c.quarantined().get(&v.file.file_ref()), Some(&4));
    let mut other = v.clone();
    other.file.range = Some(((0, 1), (0, 9)));
    assert!(matches!(
        c.apply(&Record::new(5, 0, T0, other.to_body())),
        Err(CatalogueError::Conflict(_))
    ));
}

mod lost_range {
    use std::collections::BTreeSet;

    use kvik_files::catalogue::Catalogue;
    use kvik_files::desc::{FileClass, FileDescription, FileRef};
    use kvik_files::lost::{Refused, lost_range_check};
    use kvik_files::record::{Body, Publish, Record};

    use super::support::*;

    /// Segments 1 (1..=10) and 2 (11..=20); a run of two split parts over segment 1 (100, 101, run 100) and one file
    /// over segment 2 (102, run 102).
    fn store() -> (Catalogue, FileDescription, FileDescription, FileDescription) {
        let a = compacted(100, FileClass::Current, (1, 10), &[seg_ref(1)]);
        let b = compacted(101, FileClass::Current, (1, 10), &[seg_ref(1)]);
        let x = compacted(102, FileClass::Current, (11, 20), &[seg_ref(2)]);
        let lay = |d: &FileDescription, run, count| {
            let mut l = layout_of(d);
            l.run_id = run;
            l.run_count = count;
            l
        };
        let run = |out: Vec<(FileDescription, u64, u32)>| {
            Body::Publish(Publish {
                published: out.iter().map(|o| o.0.clone()).collect(),
                layouts: out.iter().map(|o| lay(&o.0, o.1, o.2)).collect(),
                retired: vec![],
            })
        };
        let c = Catalogue::replay(&[
            Record::new(
                1,
                0,
                T0,
                Body::Sealed(vec![segment(1, 1, 10), segment(2, 11, 20)]),
            ),
            Record::new(
                2,
                0,
                T0,
                run(vec![(a.clone(), 100, 2), (b.clone(), 100, 2)]),
            ),
            Record::new(3, 0, T0, run(vec![(x.clone(), 102, 1)])),
        ])
        .unwrap();
        (c, a, b, x)
    }

    use kvik_files::damage::Damaged;

    fn set(fs: &[FileRef]) -> BTreeSet<FileRef> {
        fs.iter().copied().collect()
    }

    #[test]
    fn a_released_range_of_a_damaged_file_whose_split_sibling_is_readable_may_be_recorded_lost() {
        let (c, a, _, _) = store();
        let damaged = Damaged::of([a.file_ref()], &c);
        assert_eq!(
            lost_range_check(
                &c,
                (0, 2),
                (0, 9),
                &set(&[seg_ref(2)]),
                &damaged,
                &BTreeSet::new()
            ),
            Ok(a.file_ref())
        );
    }

    #[test]
    fn a_range_whose_damaged_holder_has_a_retired_input_still_on_disk_is_refused() {
        let (mut c, a, b, _) = store();
        let m = compacted(
            104,
            FileClass::Current,
            (1, 10),
            &[a.file_ref(), b.file_ref()],
        );
        c.apply(&Record::new(
            4,
            0,
            T0,
            Body::Publish(Publish {
                published: vec![m.clone()],
                layouts: vec![layout_of(&m)],
                retired: vec![a.clone(), b.clone()],
            }),
        ))
        .unwrap();
        let damaged = Damaged::of([m.file_ref()], &c);
        let none = BTreeSet::new();
        assert_eq!(
            lost_range_check(&c, (0, 2), (0, 9), &none, &damaged, &set(&[b.file_ref()])),
            Err(Refused::InputsHeld(b.file_ref()))
        );
        assert_eq!(
            lost_range_check(&c, (0, 2), (0, 9), &none, &damaged, &none),
            Ok(m.file_ref())
        );
        let n = compacted(105, FileClass::Current, (1, 10), &[m.file_ref()]);
        c.apply(&Record::new(
            5,
            0,
            T0,
            Body::Publish(Publish {
                published: vec![n.clone()],
                layouts: vec![layout_of(&n)],
                retired: vec![m.clone()],
            }),
        ))
        .unwrap();
        assert_eq!(
            lost_range_check(
                &c,
                (0, 2),
                (0, 9),
                &none,
                &Damaged::of([n.file_ref()], &c),
                &set(&[a.file_ref()])
            ),
            Err(Refused::InputsHeld(a.file_ref()))
        );
    }

    #[test]
    fn a_range_the_local_log_still_holds_is_refused() {
        let (c, a, _, _) = store();
        let damaged = Damaged::of([a.file_ref()], &c);
        assert_eq!(
            lost_range_check(
                &c,
                (0, 1),
                (0, 10),
                &set(&[seg_ref(1)]),
                &damaged,
                &BTreeSet::new()
            ),
            Err(Refused::LogHolds(seg_ref(1)))
        );
    }

    #[test]
    fn a_range_a_readable_file_of_another_run_holds_or_no_damaged_file_holds_is_refused() {
        let (c, a, _, x) = store();
        let mut c2 = c.clone();
        let over = compacted(103, FileClass::Revision, (5, 12), &[seg_ref(1), seg_ref(2)]);
        c2.apply(&Record::new(
            4,
            0,
            T0,
            Body::Publish(Publish {
                published: vec![over.clone()],
                ..Default::default()
            }),
        ))
        .unwrap();
        let damaged = Damaged::of([a.file_ref()], &c);
        assert_eq!(
            lost_range_check(
                &c2,
                (0, 4),
                (0, 6),
                &BTreeSet::new(),
                &damaged,
                &BTreeSet::new()
            ),
            Err(Refused::FileHolds(over.file_ref()))
        );
        assert_eq!(
            lost_range_check(
                &c,
                (0, 9),
                (0, 11),
                &BTreeSet::new(),
                &damaged,
                &BTreeSet::new()
            ),
            Err(Refused::NotDamaged)
        );
        assert_eq!(
            lost_range_check(
                &c,
                (0, 11),
                (0, 12),
                &BTreeSet::new(),
                &damaged,
                &BTreeSet::new()
            ),
            Err(Refused::NotDamaged)
        );
        let both = Damaged::of([a.file_ref(), x.file_ref()], &c);
        assert_eq!(
            lost_range_check(
                &c,
                (0, 12),
                (0, 11),
                &BTreeSet::new(),
                &both,
                &BTreeSet::new()
            ),
            Err(Refused::Empty)
        );
    }
}
