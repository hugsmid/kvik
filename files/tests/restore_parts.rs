//! A restore record in parts, `0x25` field 19 (`format.md` A.14; Q-13743, Q-13744).

mod support;

use std::collections::BTreeSet;

use kvik_files::appender::{Appender, Opened};
use kvik_files::catalogue::{Catalogue, CatalogueError, Tier};
use kvik_files::desc::FileDescription;
use kvik_files::image::read;
use kvik_files::rebuild::{RebuildError, plan};
use kvik_files::record::{Body, Record, RecordError, record_type};
use kvik_files::restore::{
    Joined, PART_BODY_MAX, PartRecord, RestoreFindings, RestorePart, RestoreRecord, RestoredFile,
    UNFINISHED, join, whole_restores,
};
use kvik_files::tier::DeepCopy;
use kvik_log::block::BLOCK_HEADER_LEN;
use kvik_log::crc::crc32c;
use kvik_log::manifest::{LossCause, read_manifest};
use kvik_log::mark::ResetStamp;
use kvik_log::setaside::RestoredEnd;
use proptest::prelude::*;
use support::rebuild::*;
use support::*;

fn file(id: u64, restatement: u32) -> RestoredFile {
    let description = FileDescription {
        generation: 1,
        range: Some(((1, id * 10), (1, id * 10 + 9))),
        ..segment(id, 0, 0)
    };
    RestoredFile {
        description,
        tier: Tier::Hot,
        copy: DeepCopy {
            size: 4096 + id,
            sha256: [9; 32],
            restatement,
        },
    }
}

fn restored(files: Vec<RestoredFile>) -> RestoreRecord {
    RestoreRecord {
        generation: 2,
        stamp: ResetStamp {
            sequence: 1,
            nonce: 9,
        },
        source_generation: 1,
        restored_end: (1, 39),
        carried_ends: vec![RestoredEnd {
            generation: 1,
            end: (0, 12),
        }],
        losses: Vec::new(),
        acknowledgements: Vec::new(),
        entry_losses: Vec::new(),
        files,
        file_losses: Vec::new(),
        file_loss_acks: Vec::new(),
        log_loss_acks: Vec::new(),
        drill: false,
    }
}

/// Three parts of one file each.
fn three() -> Vec<Body> {
    let b = restored((1..4).map(|i| file(i, 0)).collect()).to_bodies(300);
    assert_eq!(b.len(), 3);
    b
}

fn records(bodies: Vec<Body>) -> Vec<Record> {
    (1..)
        .zip(bodies)
        .map(|(e, b)| Record::new(e, 2, T0, b))
        .collect()
}

fn fields(b: &Body) -> &[(u16, Vec<u8>)] {
    match b {
        Body::Other { fields, .. } => fields,
        _ => unreachable!(),
    }
}

/// `b` with the value of field `id` changed.
fn with(mut b: Body, id: u16, f: impl Fn(&mut Vec<u8>)) -> Body {
    if let Body::Other { fields, .. } = &mut b {
        f(&mut fields.iter_mut().find(|(i, _)| *i == id).unwrap().1);
    }
    b
}

fn joined(bodies: &[Body]) -> Result<Option<RestoreRecord>, RecordError> {
    let mut open = None;
    for b in bodies {
        match join(open.take(), PartRecord::from_body(b).unwrap()?)? {
            Joined::Whole(r) => return Ok(Some(r)),
            Joined::Open(j) => open = Some(j),
        }
    }
    Ok(None)
}

#[test]
fn a_restore_record_that_fits_a_block_is_written_without_field_19() {
    let r = RestoreRecord {
        losses: vec![lost(4, 4, 6, LossCause::Corruption, false)],
        ..restored(vec![file(1, 0), file(2, 3)])
    };
    let bodies = r.to_bodies(PART_BODY_MAX);
    assert_eq!(bodies, [r.to_body()]);
    assert!(fields(&bodies[0]).iter().all(|(id, _)| *id != 19));
    let b = Record::new(1, 2, T0, bodies[0].clone()).encode().unwrap();
    // The bytes the record had before field 19 was laid out.
    assert_eq!((b.len(), crc32c(&b)), (528, 4_166_494_789));
}

/// A restore record with some of its file losses acknowledged and some of its losses seen.
fn acked_record() -> impl Strategy<Value = RestoreRecord> {
    (restore_record(), any::<[bool; 3]>(), any::<[bool; 3]>()).prop_map(|(mut r, acked, seen)| {
        r.file_loss_acks = r
            .file_losses
            .iter()
            .zip(acked)
            .filter(|(_, a)| *a)
            .map(|(l, _)| (l.identity, l.file_id))
            .collect();
        r.log_loss_acks = r
            .losses
            .iter()
            .zip(seen)
            .filter(|(_, s)| *s)
            .map(|(l, _)| l.identity)
            .collect();
        r
    })
}

proptest! {
    #[test]
    fn a_split_record_joins_to_the_record_it_was_split_from(r in acked_record(), max in 100usize..1500) {
        let findings = RestoreFindings {
            unnamed: 3,
            marker_fallback: Some(kvik_files::restore::MarkerFallback { generation: 1, used: 2, passed_over: 1 }),
        };
        let mut bodies = r.to_bodies(max);
        prop_assert_eq!(joined(&bodies).unwrap().unwrap(), r.clone());
        let n = bodies.len() as u32;
        if n == 1 {
            prop_assert_eq!(&bodies[0], &r.to_body());
        }
        findings.push(&mut bodies[0]);
        for (i, b) in (1..).zip(&bodies) {
            let p = PartRecord::from_body(b).unwrap().unwrap();
            prop_assert_eq!(p.part, (n > 1).then_some(RestorePart { number: i, of: n }));
            prop_assert_eq!(p.record.check(), Ok(()));
            prop_assert_eq!(&p.record.file_loss_acks.len(), &fields(b).iter().filter(|(id, _)| *id == 15).count());
            prop_assert_eq!(&p.record.log_loss_acks.len(), &fields(b).iter().filter(|(id, _)| *id == 0x8003).count());
            prop_assert_eq!(RestoreRecord::from_body(b).unwrap().is_ok(), n == 1);
            let rec = Record::new(u64::from(i), r.generation, T0, b.clone());
            let bytes = rec.encode().unwrap();
            let len = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
            let items = fields(b).iter().filter(|(id, _)| matches!(id, 5..=9 | 14)).count();
            prop_assert!(len <= max || items <= 1, "{} of {} bytes", items, len);
            let back = Record::decode(bytes[0], false, &bytes[BLOCK_HEADER_LEN..BLOCK_HEADER_LEN + len]);
            prop_assert_eq!(back, Ok(rec));
        }
    }

    #[test]
    fn the_fold_of_the_parts_equals_the_fold_of_the_whole_record(r in acked_record(), max in 100usize..1500, carried in any::<bool>()) {
        let record = |epoch: u64, body| Record {
            old_epoch: carried.then_some(epoch),
            ..Record::new(epoch, r.generation, T0, body)
        };
        let parts: Vec<Record> = (1..).zip(r.to_bodies(max)).map(|(e, b)| record(e, b)).collect();
        let whole = record(parts.len() as u64, r.to_body());
        prop_assert_eq!(Catalogue::replay(&parts), Catalogue::replay([&whole]));
        prop_assert_eq!(Catalogue::replay_valid(&parts), Catalogue::replay_valid([&whole]));
    }
}

#[test]
fn a_missing_a_repeated_and_a_swapped_part_and_mixed_stamps_counts_ends_or_drill_are_refused() {
    let p = three();
    let pick = |is: &[usize]| is.iter().map(|i| p[*i].clone()).collect::<Vec<_>>();
    let second = |b: Body| vec![p[0].clone(), b, p[2].clone()];
    let mut drill = PartRecord::from_body(&p[1]).unwrap().unwrap();
    drill.record.drill = true;
    let whole = restored(vec![file(2, 0)]).to_body();
    let bad: Vec<(&str, Vec<Body>)> = vec![
        ("no last part", pick(&[0, 1])),
        ("no middle part", pick(&[0, 2])),
        ("no first part", pick(&[1, 2])),
        ("the last alone", pick(&[2])),
        ("the first twice", pick(&[0, 0, 1, 2])),
        ("the second twice", pick(&[0, 1, 1, 2])),
        ("the last twice", pick(&[0, 1, 2, 2])),
        ("swapped", pick(&[0, 2, 1])),
        (
            "another nonce",
            second(with(p[1].clone(), 2, |v| v[8] ^= 1)),
        ),
        (
            "another count",
            second(with(p[1].clone(), 19, |v| v[4] = 4)),
        ),
        (
            "another source",
            second(with(p[1].clone(), 3, |v| v[0] = 0)),
        ),
        ("another end", second(with(p[1].clone(), 4, |v| v[4] ^= 1))),
        ("a drill's", second(drill.to_body())),
        ("a whole record", second(whole)),
    ];
    let good = Catalogue::replay(&records(p.clone())).unwrap();
    assert!(!good.restore_unfinished());
    assert_eq!(good.restores().len(), 1);
    for (what, bodies) in bad {
        let rs = records(bodies);
        for r in [Catalogue::replay(&rs), Catalogue::replay_valid(&rs)] {
            assert!(
                matches!(r, Err(CatalogueError::Restore(RecordError::Invalid(_)))),
                "{what}: {r:?}"
            );
        }
        if what != "the last twice" {
            assert_eq!(whole_restores(&rs), BTreeSet::new(), "{what}");
        }
    }
    // Another generation is refused by the record that holds the part, too.
    let other = with(p[1].clone(), 1, |v| v[0] = 3);
    assert!(join_two(&p[0], &other).is_err());
    let mut rs = records(vec![p[0].clone(), other, p[2].clone()]);
    rs[1].generation = 3;
    assert!(Catalogue::replay(&rs).is_err());
}

fn join_two(a: &Body, b: &Body) -> Result<Option<RestoreRecord>, RecordError> {
    joined(&[a.clone(), b.clone()])
}

#[test]
fn files_out_of_order_across_two_parts_are_refused_by_the_check_of_the_joined_record() {
    let part = |number, id| {
        PartRecord {
            part: Some(RestorePart { number, of: 2 }),
            record: RestoreRecord {
                carried_ends: Vec::new(),
                ..restored(vec![file(id, 0)])
            },
        }
        .to_body()
    };
    assert!(join_two(&part(1, 1), &part(2, 2)).unwrap().is_some());
    for (a, b) in [(2, 1), (1, 1)] {
        assert!(join_two(&part(1, a), &part(2, b)).is_err());
        assert!(Catalogue::replay(&records(vec![part(1, a), part(2, b)])).is_err());
    }
}

/// A refused part changes nothing, and the run goes on with the right one.
#[test]
fn a_refused_part_leaves_the_catalogue_as_it_was() {
    let rs = records(three());
    let mut c = Catalogue::new();
    c.apply(&rs[0]).unwrap();
    assert!(c.restore_unfinished() && c.restores().is_empty());
    assert_eq!(c.files().count(), 0);
    let before = c.clone();
    assert!(c.apply(&rs[2]).is_err());
    assert_eq!(c, before);
    c.apply(&rs[1]).unwrap();
    c.apply(&rs[2]).unwrap();
    assert_eq!(c, Catalogue::replay(&rs).unwrap());
}

#[test]
fn the_appender_writes_no_part_on_its_own_and_goes_on() {
    let fs = fs_with(&manifest_bytes(&[]));
    let Opened::Ready(mut app) = Appender::open(&fs, &dir(), STORE_ID, 0).unwrap() else {
        panic!("an empty manifest does not open");
    };
    for b in three() {
        assert!(app.append(b, T0).is_err());
    }
    assert_eq!(app.append(Body::Empty, T0).unwrap(), 1);
}

#[test]
fn a_run_carried_in_part_only_is_refused() {
    for carried in [&[1][..], &[3], &[2, 3], &[1, 2]] {
        let mut rs = records(three());
        for r in &mut rs {
            r.old_epoch = carried.contains(&r.epoch).then_some(r.epoch);
        }
        assert_eq!(
            Catalogue::replay(&rs),
            Err(CatalogueError::Restore(RecordError::Invalid(
                "a restore record carried in part"
            ))),
            "{carried:?}"
        );
    }
}

#[test]
fn a_second_restore_record_in_parts_is_refused_at_its_first_part() {
    let mut rs = records([three(), three()].concat());
    let mut c = Catalogue::replay(&rs[..3]).unwrap();
    assert!(c.apply(&rs[3]).is_err());
    for r in &mut rs {
        r.old_epoch = Some(r.epoch);
    }
    assert!(Catalogue::replay(&rs).is_ok(), "carried, as a whole record");
}

#[test]
fn field_19_of_another_length_or_out_of_range_is_invalid() {
    let pair = |i: u32, n: u32| [i.to_le_bytes(), n.to_le_bytes()].concat();
    let long = [pair(1, 2), vec![0]].concat();
    for v in [
        vec![],
        vec![1, 0, 0, 0],
        long,
        pair(0, 2),
        pair(1, 1),
        pair(1, 0),
        pair(3, 2),
        pair(0, 0),
    ] {
        let b = with(three().remove(0), 19, |x| *x = v.clone());
        assert!(
            matches!(
                PartRecord::from_body(&b),
                Some(Err(RecordError::Invalid(_)))
            ),
            "{v:?}"
        );
        assert!(Record::new(1, 2, T0, b).encode().is_err(), "{v:?}");
    }
    let mut twice = three().remove(0);
    if let Body::Other { fields, .. } = &mut twice {
        fields.push((19, pair(1, 3)));
    }
    assert!(PartRecord::from_body(&twice).unwrap().is_err());
}

#[test]
fn a_record_between_two_parts_is_refused() {
    let p = three();
    for at in [1, 2] {
        let mut bodies = p.clone();
        bodies.insert(at, Body::Empty);
        let rs = records(bodies);
        assert!(matches!(
            Catalogue::replay(&rs),
            Err(CatalogueError::Restore(_))
        ));
        assert!(whole_restores(&rs).is_empty());
    }
}

/// The parts, then a sealed segment, an empty record and another.
fn history(bodies: Vec<Body>) -> History {
    let mut bodies = bodies;
    let later = FileDescription {
        generation: 2,
        range: Some(((2, 1), (2, 5))),
        ..segment(900_000, 0, 0)
    };
    bodies.extend([Body::Sealed(vec![later]), Body::Empty, Body::Empty]);
    History {
        records: records(bodies),
        ..closed(store())
    }
}

/// Q-13744: a rebuild adds field 100 to a part as long as `to_bodies` makes one, the findings in it.
#[test]
fn a_rebuild_carries_full_parts_in_order_and_folds_the_same() {
    let r = restored((1..=131_080).map(|i| file(i, 0)).collect());
    let mut bodies = r.to_bodies(PART_BODY_MAX);
    assert_eq!(bodies.len(), 2);
    RestoreFindings {
        unnamed: 3,
        marker_fallback: Some(kvik_files::restore::MarkerFallback {
            generation: 1,
            used: 2,
            passed_over: 1,
        }),
    }
    .push(&mut bodies[0]);
    let h = History {
        files: Vec::new(),
        losses: Vec::new(),
        ..history(bodies.clone())
    };
    let full = h.records[0].encode().unwrap().len() - BLOCK_HEADER_LEN;
    assert!((PART_BODY_MAX - 128..=PART_BODY_MAX).contains(&full));
    // The empty record after the sealed segment.
    let (_, img) = image_with_corrupt(&h, &[3]);
    let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
    assert!(p.rebuild_record().is_some());
    let carried: Vec<_> = p
        .records
        .iter()
        .skip(1)
        .take(2)
        .map(|r| (r.old_epoch, r.body.clone()))
        .collect();
    assert_eq!(
        carried,
        [(Some(1), bodies[0].clone()), (Some(2), bodies[1].clone())]
    );
    assert_eq!(p.catalogue.restores(), [r]);
    let again = read(&manifest_bytes(&p.records), &STORE_ID).unwrap();
    assert_eq!(Catalogue::replay(again.records()).unwrap(), p.catalogue);
}

#[test]
fn a_rebuild_without_every_part_is_refused_as_without_a_restore_record() {
    let h = history(three());
    for damaged in [&[0][..], &[1], &[2], &[0, 2], &[0, 1, 2]] {
        let (_, img) = image_with_corrupt(&h, damaged);
        assert!(
            matches!(
                plan(&input(&img, &h), &FakeVerifier::default()),
                Err(RebuildError::RestoreRecord(2))
            ),
            "{damaged:?}"
        );
    }
}

/// The start's reader takes each part for itself, so what it lists is what the whole record would give it.
#[test]
fn listed_segments_and_carried_losses_are_the_union_over_the_parts() {
    let r = RestoreRecord {
        losses: (1..5)
            .map(|i| lost(i, i, i, LossCause::LostInBucket, false))
            .collect(),
        ..restored((1..6).map(|i| file(i, i as u32 % 2)).collect())
    };
    let seen = |bodies: Vec<Body>| {
        let bytes = manifest_bytes(&records(bodies));
        let m = read_manifest(&bytes, &STORE_ID).unwrap();
        let lost: Vec<_> = m.lost_ranges().cloned().collect();
        (kvik_log::manifest::listed_segments(&bytes, &m), lost)
    };
    let parts = r.to_bodies(300);
    assert!(parts.len() > 4, "{}", parts.len());
    let whole = seen(vec![r.to_body()]);
    assert_eq!((whole.0.len(), whole.1.len()), (5, 4));
    assert_eq!(seen(parts), whole);
}

#[test]
fn a_manifest_that_ends_inside_a_run_names_what_is_missing() {
    let mut rs = records(three());
    rs.pop();
    assert_eq!(
        Catalogue::replay(&rs),
        Err(CatalogueError::Restore(UNFINISHED))
    );
    assert!(
        rs.iter()
            .all(|r| r.body.record_type() == record_type::RESTORE)
    );
}
