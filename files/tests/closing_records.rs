//! `0x24` outcomes 1 and 2 and field 4, the closing records of self-repair (`format.md` A.14; `spec.md` §8
//! Self-repair), and what they close (repair-85c I-6, I-12, I-14; Q-10425).

mod support;

use std::fs;
use std::path::PathBuf;

use kvik_files::catalogue::Catalogue;
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileClass, FileDescription};
use kvik_files::image::read;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{
    AckedLoss, Acknowledgement, Body, OUTCOME_OPERATOR, OUTCOME_RESEND_ENDED, OUTCOME_RESTORED,
    Publish, Record, record_type,
};
use kvik_log::block::FLAG_SKIPPABLE;
use kvik_log::manifest::{LossCause, LostRange, read_manifest};
use support::*;

fn golden_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/closing-records.manifest")
}

fn entry(identity: u64, first: u64, last: u64) -> AckedLoss {
    AckedLoss {
        identity: (0, identity),
        first: (0, first),
        last: (0, last),
    }
}

fn closing(epoch: u64, outcome: u8, restored: Option<u64>, e: AckedLoss) -> Record {
    Record::new(
        epoch,
        0,
        T0 + epoch as i64,
        Body::Acknowledgement(Acknowledgement {
            losses: vec![e],
            outcome: Some(outcome),
            restored,
            ..Default::default()
        }),
    )
}

fn lost_at(epoch: u64, l: LostRange) -> Record {
    Record::new(epoch, 0, T0 + epoch as i64, Body::LostRange(l))
}

/// Segments 1 and 2 sealed; loss 4 (4–6) closed as re-send ended; loss 12 (12–14) closed as restored in full (3
/// positions), then 13 lost again under the same identity.
fn closing_records() -> Vec<Record> {
    vec![
        Record::new(
            1,
            0,
            T0,
            Body::Sealed(vec![segment(1, 1, 10), segment(2, 11, 20)]),
        ),
        lost_at(2, lost(4, 4, 6, LossCause::Corruption, false)),
        closing(3, OUTCOME_RESEND_ENDED, None, entry(4, 4, 6)),
        lost_at(4, lost(12, 12, 14, LossCause::Corruption, false)),
        closing(5, OUTCOME_RESTORED, Some(3), entry(12, 12, 14)),
        lost_at(6, lost(12, 13, 13, LossCause::Corruption, true)),
    ]
}

#[test]
fn the_closing_records_golden_file_is_what_the_generator_writes_and_folds_as_it_shows() {
    let records = closing_records();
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
    assert!(c.loss((0, 4)).unwrap().acknowledged);
    assert!(!c.loss((0, 12)).unwrap().acknowledged);
    let (_, restored) = c.closings().find(|(id, _)| *id == (0, 12)).unwrap();
    assert_eq!((restored.outcome, restored.restored), (1, Some(3)));
    assert!(c.closing_void(restored));
    assert!(c.seen().is_empty(), "a closing record sees nothing");
}

/// The fields one record's list holds, in order, as `(id, value)`.
fn fields(body: &[u8]) -> Vec<(u16, Vec<u8>)> {
    let mut out = Vec::new();
    let mut at = 24;
    while at + 4 <= body.len() {
        let id = u16::from_le_bytes([body[at], body[at + 1]]);
        let len = u16::from_le_bytes([body[at + 2], body[at + 3]]) as usize;
        out.push((id, body[at + 4..at + 4 + len].to_vec()));
        at = (at + 4 + len).div_ceil(4) * 4;
    }
    out
}

/// The refusal both parsers made before roadmap 8.5c (Q-7300, Q-7576, Q-7840): a critical record whose first
/// one-byte field 3 is not 3 to 5, or with a critical field other than 1, 2, 3, 5 and 100.
fn refused_before_closing_records(block: &[u8]) -> bool {
    let len = u32::from_le_bytes(block[4..8].try_into().unwrap()) as usize;
    let f = fields(&block[16..16 + len]);
    block[0] == record_type::ACKNOWLEDGEMENT
        && block[1] & FLAG_SKIPPABLE == 0
        && (f
            .iter()
            .find(|(id, _)| *id == 3)
            .is_some_and(|(_, v)| matches!(v[..], [o] if !(3..=5).contains(&o)))
            || f.iter()
                .any(|(id, _)| *id < 0x8000 && !matches!(id, 1 | 2 | 3 | 5 | 100)))
}

/// The base's predicate restated here; the base's own two parsers were run on the golden and refuse it alike.
#[test]
fn an_old_parser_refuses_a_closing_record() {
    let bytes = manifest_bytes(&closing_records());
    let img = read(&bytes, &STORE_ID).unwrap();
    let refused: Vec<u64> = img
        .records
        .iter()
        .filter(|r| refused_before_closing_records(&bytes[r.offset as usize..r.end as usize]))
        .map(|r| r.record.epoch)
        .collect();
    assert_eq!(refused, [3, 5]);
    let operator = manifest_bytes(&[closing(3, OUTCOME_OPERATOR, None, entry(4, 4, 6))]);
    let img = read(&operator, &STORE_ID).unwrap();
    let r = &img.records[0];
    assert!(!refused_before_closing_records(
        &operator[r.offset as usize..r.end as usize]
    ));
}

#[test]
fn a_closing_record_names_one_loss_and_nothing_else() {
    let ok = |a: Acknowledgement| {
        Record::new(3, 0, T0, Body::Acknowledgement(a))
            .encode()
            .is_ok()
    };
    let one = Acknowledgement {
        losses: vec![entry(4, 4, 6)],
        outcome: Some(OUTCOME_RESEND_ENDED),
        ..Default::default()
    };
    assert!(ok(one.clone()));
    assert!(ok(Acknowledgement {
        outcome: Some(OUTCOME_RESTORED),
        restored: Some(3),
        ..one.clone()
    }));
    for bad in [
        Acknowledgement {
            outcome: Some(OUTCOME_RESTORED),
            ..one.clone()
        },
        Acknowledgement {
            restored: Some(3),
            ..one.clone()
        },
        Acknowledgement {
            restored: Some(3),
            outcome: Some(OUTCOME_OPERATOR),
            ..one.clone()
        },
        Acknowledgement {
            losses: vec![entry(4, 4, 6), entry(8, 8, 9)],
            ..one.clone()
        },
        Acknowledgement {
            losses: Vec::new(),
            seen: vec![Corruption::Record(2)],
            ..one.clone()
        },
        Acknowledgement {
            seen: vec![Corruption::Loss((0, 4))],
            ..one.clone()
        },
        Acknowledgement {
            rebuild: Some(2),
            ..one.clone()
        },
    ] {
        assert!(!ok(bad.clone()), "{bad:?}");
    }
}

fn a() -> FileDescription {
    compacted(100, FileClass::Current, (1, 10), &[seg_ref(1)])
}

fn b() -> FileDescription {
    compacted(101, FileClass::Current, (1, 10), &[seg_ref(1)])
}

fn base() -> Vec<Record> {
    vec![
        Record::new(1, 0, T0, Body::Sealed(vec![segment(1, 1, 10)])),
        Record::new(
            2,
            0,
            T0,
            Body::Publish(Publish {
                left_out: Vec::new(),
                published: vec![a(), b()],
                layouts: vec![layout_of(&a()), layout_of(&b())],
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

fn file_lost(epoch: u64, identity: u64, d: &FileDescription, extends: bool) -> Record {
    let ((_, first), (_, last)) = d.range.unwrap();
    lost_at(
        epoch,
        LostRange {
            positions: Some(10),
            file_id: d.file_id,
            ..lost(identity, first, last, LossCause::Corruption, extends)
        },
    )
}

fn replay(extra: Vec<Record>) -> Catalogue {
    Catalogue::replay(&[base(), extra].concat()).unwrap()
}

fn finding(d: &FileDescription, epoch: u64) -> Corruption {
    Corruption::File {
        file: d.file_ref(),
        epoch,
    }
}

/// An outcome 3, or none, keeps its meaning: only outcomes 1 and 2 close a file's part by epoch (Q-10425).
#[test]
fn an_old_acknowledgement_above_a_file_record_closes_nothing_by_position() {
    let lost = vec![quarantine(3, a()), file_lost(4, 1, &a(), false)];
    for outcome in [None, Some(OUTCOME_OPERATOR)] {
        let old = Record::new(
            5,
            0,
            T0,
            Body::Acknowledgement(Acknowledgement {
                losses: vec![entry(1, 1, 10)],
                outcome,
                ..Default::default()
            }),
        );
        let c = replay([lost.clone(), vec![old]].concat());
        assert!(!c.loss((0, 1)).unwrap().acknowledged, "{outcome:?}");
    }
}

#[test]
fn a_closing_record_closes_a_file_scoped_loss_and_leaves_its_alert() {
    for (outcome, restored) in [(OUTCOME_RESEND_ENDED, None), (OUTCOME_RESTORED, Some(10))] {
        let c = replay(vec![
            quarantine(3, a()),
            file_lost(4, 1, &a(), false),
            closing(5, outcome, restored, entry(1, 1, 10)),
        ]);
        assert!(c.loss((0, 1)).unwrap().acknowledged, "{outcome}");
        assert!(
            c.corruptions()
                .any(|(k, seen)| k == finding(&a(), 3) && !seen),
            "{outcome}"
        );
    }
}

#[test]
fn a_closing_record_below_a_file_record_closes_nothing() {
    let c = replay(vec![
        Record::new(
            3,
            0,
            T0,
            Body::LostRange(lost(1, 1, 10, LossCause::Corruption, false)),
        ),
        closing(4, OUTCOME_RESEND_ENDED, None, entry(1, 1, 10)),
        quarantine(5, a()),
        file_lost(6, 1, &a(), true),
    ]);
    let l = c.loss((0, 1)).unwrap();
    assert!(l.log_acknowledged && !l.acknowledged);
}

#[test]
fn a_second_file_lost_under_a_closed_identity_opens_it_again() {
    let first = vec![
        quarantine(3, a()),
        file_lost(4, 1, &a(), false),
        closing(5, OUTCOME_RESEND_ENDED, None, entry(1, 1, 10)),
    ];
    assert!(replay(first.clone()).loss((0, 1)).unwrap().acknowledged);
    let c = replay([first, vec![quarantine(6, b()), file_lost(7, 1, &b(), true)]].concat());
    assert!(!c.loss((0, 1)).unwrap().acknowledged);
}

#[test]
fn a_loss_restored_and_lost_again_is_open_again() {
    let log = |e| lost_at(e, lost(4, 4, 6, LossCause::Corruption, e > 3));
    let restored = closing(4, OUTCOME_RESTORED, Some(3), entry(4, 4, 6));
    let c = Catalogue::replay(&[log(3), restored.clone()]).unwrap();
    assert!(c.loss((0, 4)).unwrap().acknowledged);
    let c = Catalogue::replay(&[log(3), restored.clone(), log(5)]).unwrap();
    assert!(!c.loss((0, 4)).unwrap().acknowledged);
    let ended = closing(6, OUTCOME_RESEND_ENDED, None, entry(4, 4, 6));
    let c = Catalogue::replay(&[log(3), restored, log(5), ended]).unwrap();
    assert!(
        c.loss((0, 4)).unwrap().acknowledged,
        "a later closing record"
    );
    let files = replay(vec![
        quarantine(3, a()),
        file_lost(4, 1, &a(), false),
        closing(5, OUTCOME_RESTORED, Some(10), entry(1, 1, 10)),
        quarantine(6, a()),
        file_lost(7, 1, &a(), true),
    ]);
    assert!(!files.loss((0, 1)).unwrap().acknowledged);
}

#[test]
fn re_send_ended_is_not_voided_by_a_later_record_of_the_same_range() {
    let log = |e| lost_at(e, lost(4, 4, 6, LossCause::Corruption, e > 3));
    let c = Catalogue::replay(&[
        log(3),
        closing(4, OUTCOME_RESEND_ENDED, None, entry(4, 4, 6)),
        log(5),
    ])
    .unwrap();
    assert!(c.loss((0, 4)).unwrap().acknowledged);
}

fn acked_losses(n: u64) -> Vec<Record> {
    let mut records = vec![Record::new(
        1,
        0,
        T0,
        Body::Sealed(vec![segment(1, 1, 10 * n + 10)]),
    )];
    for i in 0..n {
        let p = 10 * i + 5;
        let e = 2 + 2 * i;
        records.push(Record::new(
            e,
            0,
            T0,
            Body::LostRange(lost(p, p, p + 2, LossCause::Corruption, false)),
        ));
        records.push(Record::new(
            e + 1,
            0,
            T0,
            Body::Acknowledgement(Acknowledgement {
                losses: vec![entry(p, p, p + 2)],
                ..Default::default()
            }),
        ));
    }
    records
}

fn fastest_fold(records: &[Record]) -> std::time::Duration {
    (0..3)
        .map(|_| {
            let t = std::time::Instant::now();
            let c = Catalogue::replay(records).unwrap();
            assert!(c.losses().all(|l| l.acknowledged));
            t.elapsed()
        })
        .min()
        .unwrap()
}

#[test]
fn folding_acknowledged_losses_grows_near_linearly() {
    let small = fastest_fold(&acked_losses(500));
    let large = fastest_fold(&acked_losses(2000));
    // Four times the records: linear is 4x, the per-record refresh it replaced was 64x.
    assert!(
        large < small * 16 + std::time::Duration::from_millis(50),
        "500: {small:?}, 2000: {large:?}"
    );
}

#[test]
fn appending_record_by_record_equals_the_deferred_replay() {
    let records = acked_losses(40);
    let mut c = Catalogue::new();
    for r in &records {
        c.apply(r).unwrap();
    }
    assert_eq!(c, Catalogue::replay(&records).unwrap());
    assert_eq!(c, Catalogue::replay_valid(&records).unwrap());
}

proptest::proptest! {
    #[test]
    fn appending_generated_histories_record_by_record_equals_the_deferred_replay(h in history()) {
        let mut c = Catalogue::new();
        for r in &h.records {
            c.apply(r).unwrap();
        }
        proptest::prop_assert_eq!(&c, &Catalogue::replay(&h.records).unwrap());
    }
}

#[test]
fn two_abutting_entries_of_its_identity_close_a_loss() {
    let records = vec![
        Record::new(1, 0, T0, Body::Sealed(vec![segment(1, 1, 20)])),
        Record::new(
            2,
            0,
            T0,
            Body::LostRange(lost(5, 5, 9, LossCause::Corruption, false)),
        ),
        Record::new(
            3,
            0,
            T0,
            Body::Acknowledgement(Acknowledgement {
                losses: vec![entry(5, 5, 6), entry(5, 7, 9)],
                ..Default::default()
            }),
        ),
    ];
    assert!(
        Catalogue::replay(&records)
            .unwrap()
            .loss((0, 5))
            .unwrap()
            .acknowledged
    );
}
