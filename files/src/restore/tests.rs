//! The restore record's own tests.

use super::*;
use crate::desc::{FileClass, kind};
use kvik_log::manifest::LossCause;

fn loss(identity: RecordPosition, last: RecordPosition) -> LostRange {
    LostRange {
        positions: None,
        identity,
        first: identity,
        last,
        file_id: 4,
        offset: 64,
        length: 200,
        cause: LossCause::Corruption,
        boot_id: [5; 16],
        id_floor: 3,
        time_before: Some(-7),
        time_after: None,
        extends: true,
        stamp: Some(ResetStamp {
            sequence: 2,
            nonce: 9,
        }),
    }
}

fn file_loss(identity: RecordPosition, file_id: u64) -> LostRange {
    LostRange {
        positions: Some(3),
        file_id,
        offset: 0,
        extends: false,
        ..loss(identity, (identity.0, identity.1 + 2))
    }
}

fn segment(generation: u32, file_id: u64, first: u64, last: u64) -> RestoredFile {
    RestoredFile {
        description: FileDescription {
            kind: kind::LOG_SEGMENT,
            class: FileClass::None,
            generation,
            file_id,
            range: Some(((generation, first), (generation, last))),
            hash: [file_id as u8; 32],
            inputs: Vec::new(),
        },
        tier: Tier::Hot,
        copy: DeepCopy {
            size: 4096 + file_id,
            sha256: [9; 32],
            restatement: 0,
        },
    }
}

fn record() -> RestoreRecord {
    RestoreRecord {
        generation: 2,
        stamp: ResetStamp {
            sequence: 1,
            nonce: 9,
        },
        source_generation: 1,
        restored_end: (1, 30),
        carried_ends: vec![RestoredEnd {
            generation: 1,
            end: (0, 12),
        }],
        losses: vec![loss((0, 3), (0, 4)), loss((1, 7), (1, 9))],
        acknowledgements: vec![AckedLoss {
            identity: (0, 3),
            first: (0, 3),
            last: (0, 4),
        }],
        entry_losses: vec![loss((1, 20), (1, 20))],
        files: vec![segment(0, 1, 1, 12), segment(1, 5, 1, 30)],
        file_losses: vec![file_loss((1, 7), 11), file_loss((1, 7), 12)],
        file_loss_acks: Vec::new(),
        log_loss_acks: Vec::new(),
        drill: false,
    }
}

#[test]
fn set_aside_is_its_own_end_then_the_carried_ones() {
    let s = record().set_aside();
    assert_eq!(
        s.ends(),
        &[
            RestoredEnd {
                generation: 2,
                end: (1, 30)
            },
            RestoredEnd {
                generation: 1,
                end: (0, 12)
            }
        ]
    );
    assert!(s.holds((1, 31)));
    assert!(s.holds((0, 13)));
    assert!(!s.holds((0, 12)));
}

#[test]
fn generation_start_carries_generation_stamp_and_set_aside() {
    let r = record();
    let g = r.generation_start();
    assert_eq!(g.generation, 2);
    assert_eq!(g.stamp, r.stamp);
    assert_eq!(g.set_aside, r.set_aside());
}

#[test]
fn a_restore_record_round_trips_through_its_body() {
    for drill in [false, true] {
        let r = RestoreRecord { drill, ..record() };
        assert_eq!(RestoreRecord::from_body(&r.to_body()), Some(Ok(r)));
    }
}

#[test]
fn another_body_is_not_a_restore_record() {
    assert_eq!(RestoreRecord::from_body(&Body::Empty), None);
    let other = Body::Other {
        record_type: record_type::QUARANTINE,
        skippable: false,
        fields: Vec::new(),
    };
    assert_eq!(RestoreRecord::from_body(&other), None);
}

fn fields_of(b: Body) -> Vec<(u16, Vec<u8>)> {
    match b {
        Body::Other { fields, .. } => fields,
        _ => unreachable!(),
    }
}

fn decoded(fields: Vec<(u16, Vec<u8>)>) -> Result<RestoreRecord, RecordError> {
    RestoreRecord::from_body(&Body::Other {
        record_type: record_type::RESTORE,
        skippable: false,
        fields,
    })
    .unwrap()
}

#[test]
fn ignorable_fields_are_skipped_and_unknown_critical_ones_refused() {
    let mut f = fields_of(record().to_body());
    f.push((0x8001, vec![1, 2, 3]));
    assert_eq!(decoded(f.clone()), Ok(record()));
    f.push((11, vec![]));
    assert_eq!(
        decoded(f),
        Err(RecordError::Unsupported(Element::Field {
            entry_type: record_type::RESTORE,
            field: 11
        }))
    );
}

#[test]
fn a_missing_or_repeated_required_field_is_invalid() {
    for id in field::GENERATION..=field::END {
        let f: Vec<_> = fields_of(record().to_body())
            .into_iter()
            .filter(|(i, _)| *i != id)
            .collect();
        assert!(matches!(decoded(f), Err(RecordError::Invalid(_))), "{id}");
        let mut f = fields_of(record().to_body());
        let again = f.iter().find(|(i, _)| *i == id).unwrap().clone();
        f.insert(0, again);
        assert!(matches!(decoded(f), Err(RecordError::Invalid(_))), "{id}");
    }
}

#[test]
fn each_rule_of_the_layout_is_checked() {
    let bad: Vec<fn(&mut RestoreRecord)> = vec![
        |r| r.generation = 0,
        |r| r.source_generation = 2,
        |r| r.stamp.sequence = 2,
        |r| r.stamp.nonce = 0,
        |r| r.restored_end = (2, 1),
        |r| r.carried_ends[0].generation = 2,
        |r| r.carried_ends[0].end = (1, 1),
        |r| {
            r.carried_ends.push(RestoredEnd {
                generation: 1,
                end: (0, 1),
            })
        },
        |r| r.losses.swap(0, 1),
        |r| r.losses[0].first = (0, 5),
        |r| r.entry_losses[0].last = (1, 19),
        |r| r.acknowledgements.push(r.acknowledgements[0]),
        |r| r.acknowledgements[0].last = (0, 2),
        |r| r.files.swap(0, 1),
        |r| r.files[1].description.file_id = 1,
        |r| r.files[0].description.class = FileClass::Current,
        |r| r.file_losses.swap(0, 1),
        |r| r.file_losses[1].file_id = 11,
        |r| r.file_losses[0].positions = None,
        |r| r.file_losses[1].last = (1, 6),
    ];
    for (i, f) in bad.into_iter().enumerate() {
        let mut r = record();
        f(&mut r);
        assert!(r.check().is_err(), "rule {i}");
        assert!(
            matches!(
                decoded(fields_of(r.to_body())),
                Err(RecordError::Invalid(_))
            ),
            "rule {i}"
        );
    }
    assert_eq!(record().check(), Ok(()));
}

#[test]
fn malformed_values_are_invalid() {
    let set = |id: u16, v: Vec<u8>| {
        let mut f = fields_of(record().to_body());
        let at = f.iter().position(|(i, _)| *i == id).unwrap();
        f[at].1 = v;
        decoded(f)
    };
    assert!(set(field::GENERATION, vec![1]).is_err());
    assert!(set(field::STAMP, vec![0; 15]).is_err());
    assert!(set(field::END, vec![0; 13]).is_err());
    assert!(set(field::CARRIED, vec![0; 15]).is_err());
    assert!(set(field::ACK, vec![0; 35]).is_err());
    assert!(set(field::LOSS, vec![1, 0, 12]).is_err());
    assert!(set(field::FILE, vec![1; 43]).is_err());
    let mut file = fields_of(record().to_body())
        .into_iter()
        .find(|(i, _)| *i == field::FILE)
        .unwrap()
        .1;
    file[0] = 4;
    assert!(set(field::FILE, file).is_err());
    let mut f = fields_of(record().to_body());
    f.push((field::DRILL, vec![1]));
    assert!(decoded(f).is_err());
    let mut nested = nested_loss(&loss((0, 3), (0, 4)));
    fields::push(&mut nested, 14, &[]).unwrap();
    assert_eq!(
        set(field::LOSS, nested),
        Err(RecordError::Unsupported(Element::Field {
            entry_type: record_type::RESTORE,
            field: field::LOSS
        }))
    );
    let mut nested = nested_loss(&record().file_losses[0]);
    fields::push(&mut nested, 16, &[]).unwrap();
    assert_eq!(
        set(field::FILE_LOSS, nested),
        Err(RecordError::Unsupported(Element::Field {
            entry_type: record_type::RESTORE,
            field: field::FILE_LOSS
        }))
    );
}

#[test]
fn a_file_loss_is_carried_in_field_14_after_the_drill_flag() {
    let ids: Vec<u16> = fields_of(record().to_body())
        .into_iter()
        .map(|(i, _)| i)
        .collect();
    assert_eq!(&ids[ids.len() - 2..], &[14, 14]);
    let r = RestoreRecord {
        file_losses: Vec::new(),
        file_loss_acks: Vec::new(),
        log_loss_acks: Vec::new(),
        ..record()
    };
    assert!(!fields_of(r.to_body()).iter().any(|(i, _)| *i == 14));
}

#[test]
fn a_file_loss_ack_round_trips_in_field_15_and_must_name_a_carried_file_loss_once() {
    let r = record();
    let named = |i: usize| (r.file_losses[i].identity, r.file_losses[i].file_id);
    let with = |acks: Vec<(RecordPosition, u64)>| RestoreRecord {
        file_loss_acks: acks,
        log_loss_acks: Vec::new(),
        ..record()
    };
    let ok = with(vec![named(0), named(1)]);
    let f = fields_of(ok.to_body());
    assert_eq!(
        f.iter()
            .filter(|(i, _)| *i == 15)
            .map(|(_, v)| v.len())
            .collect::<Vec<_>>(),
        vec![20, 20]
    );
    assert_eq!(decoded(f), Ok(ok));
    let unnamed = (named(0).0, named(0).1 + 100);
    for bad in [
        vec![named(1), named(0)],
        vec![named(0), named(0)],
        vec![unnamed],
    ] {
        let b = with(bad);
        assert!(b.check().is_err());
        assert!(matches!(
            decoded(fields_of(b.to_body())),
            Err(RecordError::Invalid(_))
        ));
    }
    let mut f = fields_of(with(vec![named(0)]).to_body());
    let mut long = f.clone();
    f.last_mut().unwrap().1.pop();
    assert!(matches!(decoded(f), Err(RecordError::Invalid(_))));
    long.last_mut().unwrap().1.push(0);
    assert!(matches!(decoded(long), Err(RecordError::Invalid(_))));
}
