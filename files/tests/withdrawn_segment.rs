//! `0x2B`, a log segment withdrawn once recorded losses hold its whole range (`format.md` A.14; Q-11576).

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

use kvik_files::appender::{Appender, Opened};
use kvik_files::catalogue::{Catalogue, CatalogueError, Tier};
use kvik_files::compaction::{Judgement, compacted_through, judge};
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::image::read;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{
    AckedLoss, Acknowledgement, Body, LeftOut, OUTCOME_OPERATOR, OUTCOME_REBUILT_IN_PLACE,
    OUTCOME_RESEND_ENDED, OUTCOME_RESTORED, Publish, Record, RecordError, Restated, record_type,
};
use kvik_files::release::{ReadBack, expected_positions};
use kvik_files::residence::{
    RELEASED_DEEP, RELEASED_NO_COPY, RESIDES_COLD, RESIDES_HOT, Residence,
};
use kvik_files::restore::{RestoreRecord, RestoredFile};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_files::withdrawn::SegmentWithdrawn;
use kvik_log::Element;
use kvik_log::block::{FLAG_SKIPPABLE, encode_block};
use kvik_log::manifest::{LossCause, ManifestError, read_manifest, withdrawn_segments};
use kvik_log::mark::ResetStamp;
use proptest::prelude::*;
use support::release::{DAY, PUBLISHED_AT, case, check};
use support::*;

fn records(bodies: Vec<Body>) -> Vec<Record> {
    bodies
        .into_iter()
        .zip(1u64..)
        .map(|(b, e)| Record::new(e, 0, T0 + e as i64, b))
        .collect()
}

fn fold(bodies: Vec<Body>) -> Catalogue {
    Catalogue::replay(&records(bodies)).unwrap()
}

/// `b` as the next record of `c`; `carried` gives it an old epoch, as a rebuild does.
fn next(c: &Catalogue, b: Body, carried: bool) -> Record {
    let e = c.last_epoch() + 1;
    let mut r = Record::new(e, c.generation(), T0 + e as i64, b);
    r.old_epoch = carried.then_some(e);
    r
}

fn two() -> FileDescription {
    segment(2, 11, 20)
}

fn three_sealed() -> Body {
    Body::Sealed(vec![segment(1, 1, 10), two(), segment(3, 21, 30)])
}

fn loss(first: u64, last: u64) -> Body {
    let mut l = lost(first, first, last, LossCause::Corruption, false);
    l.file_id = 2;
    Body::LostRange(l)
}

fn finding() -> Corruption {
    Corruption::File {
        file: seg_ref(2),
        epoch: 2,
    }
}

fn quarantine(d: FileDescription) -> Body {
    Quarantine {
        file: d,
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    }
    .to_body()
}

fn copy(file: FileDescription, tier: Tier) -> Body {
    let sha256 = file.hash;
    CopyVerified {
        file,
        tier,
        copy: DeepCopy {
            size: 4096,
            sha256,
            restatement: 0,
        },
    }
    .to_body()
}

fn residence(d: FileDescription, residence: u8) -> Body {
    Residence {
        segments: vec![d],
        residence,
    }
    .to_body()
}

fn merged(id: u64, range: (u64, u64), inputs: &[u64]) -> Body {
    let inputs: Vec<_> = inputs.iter().map(|i| seg_ref(*i)).collect();
    let d = compacted(id, FileClass::Current, range, &inputs);
    Body::Publish(Publish {
        layouts: vec![layout_of(&d)],
        published: vec![d],
        ..Publish::default()
    })
}

/// Segments 1 to 3 sealed; segment 2 quarantined (epoch 2); two losses, 11 to 14 and 15 to 20, that hold segment 2
/// only together; segment 2 withdrawn, clearing the finding (epoch 5).
fn withdrawn_records() -> Vec<Record> {
    records(vec![
        three_sealed(),
        quarantine(two()),
        loss(11, 14),
        loss(15, 20),
        SegmentWithdrawn {
            file: two(),
            finding: Some(finding()),
        }
        .to_body(),
    ])
}

fn withdrawn() -> Catalogue {
    Catalogue::replay(&withdrawn_records()).unwrap()
}

fn assert_refused(c: &Catalogue, b: Body) {
    let r = next(c, b, false);
    let mut after = c.clone();
    let e = after.apply(&r).unwrap_err();
    assert!(matches!(e, CatalogueError::Withdrawn { .. }), "{e}: {r:?}");
    assert_eq!(c.check(&r), Err(e));
    assert_eq!(after, *c, "a refused record changes nothing");
}

#[test]
fn the_withdrawn_segment_golden_file_is_what_the_generator_writes_and_folds_as_it_shows() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/segment-withdrawn.manifest");
    let records = withdrawn_records();
    let bytes = manifest_bytes(&records);
    if std::env::var_os("KVIK_BLESS_GOLDEN").is_some() {
        fs::write(&path, &bytes).unwrap();
    }
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let img = read(&bytes, &STORE_ID).unwrap();
    assert!(!img.torn && !img.is_corrupt());
    let back: Vec<Record> = img.records().cloned().collect();
    assert_eq!(back, records);
    assert_eq!(manifest_bytes(&back), bytes);
    let log = read_manifest(&bytes, &STORE_ID).unwrap();
    assert_eq!(withdrawn_segments(&bytes, &log), [(0, 2)].into());

    let c = Catalogue::replay(&back).unwrap();
    let e = c.file(seg_ref(2)).unwrap();
    assert_eq!(
        (e.withdrawn, e.published, e.retired),
        (Some(5), Some(1), None)
    );
    let live = |refs: Vec<&kvik_files::catalogue::FileEntry>| -> Vec<u64> {
        refs.iter().map(|e| e.description.file_id).collect()
    };
    assert_eq!(live(c.live().collect()), [1, 3]);
    assert_eq!(
        live(c.at_epoch(4)),
        [1, 2, 3],
        "records before it see the file"
    );
    assert_eq!(live(c.at_epoch(5)), [1, 3]);
}

/// A parser whose highest record type is `known` refuses a critical type above it.
fn older_refusal(block: &[u8], known: u8) -> Option<u8> {
    (block[0] > known && block[1] & FLAG_SKIPPABLE == 0).then_some(block[0])
}

fn log_refusal(block: &[u8]) -> Option<Element> {
    let mut m = manifest_bytes(&[]);
    m.extend_from_slice(block);
    match read_manifest(&m, &STORE_ID) {
        Err(ManifestError::Unsupported(kvik_log::FormatError::Unsupported { element, .. })) => {
            Some(element)
        }
        _ => None,
    }
}

#[test]
fn a_parser_that_predates_the_withdrawal_refuses_type_0x2b_by_version() {
    assert_eq!(record_type::SEGMENT_WITHDRAWN, 0x2B);
    assert_eq!(kvik_log::manifest::RECORD_SEGMENT_WITHDRAWN, 0x2B);
    let mut block = withdrawn_records().pop().unwrap().encode().unwrap();
    assert_eq!(older_refusal(&block, record_type::TIER_GONE), Some(0x2B));
    assert_eq!(log_refusal(&block), None);

    // The same rule in both parsers of today, over a type still unknown.
    let len = u32::from_le_bytes(block[4..8].try_into().unwrap()) as usize;
    let body = block[16..16 + len].to_vec();
    block.clear();
    encode_block(0x2E, 0, &body, &mut block).unwrap();
    assert_eq!(log_refusal(&block), Some(Element::BlockType(0x2E)));
    assert_eq!(
        Record::decode(0x2E, false, &body),
        Err(RecordError::Unsupported(Element::BlockType(0x2E)))
    );
}

/// The verdict of the decoder on a `0x2B` body of `fields`, which the encoder must share.
fn decoded(skippable: bool, fields: &[(u16, Vec<u8>)]) -> Result<Record, RecordError> {
    let encoded = Record::new(
        2,
        0,
        T0,
        Body::Other {
            record_type: 0x2B,
            skippable,
            fields: fields.to_vec(),
        },
    )
    .encode();
    let mut body = vec![0u8; 24];
    body[0] = 2;
    for (id, v) in fields {
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&u16::try_from(v.len()).unwrap().to_le_bytes());
        body.extend_from_slice(v);
        body.resize(body.len().next_multiple_of(4), 0);
    }
    let r = Record::decode(0x2B, skippable, &body);
    assert_eq!(encoded.is_ok(), r.is_ok(), "{fields:?}");
    r
}

#[test]
fn a_withdrawal_with_a_missing_repeated_or_foreign_field_is_refused() {
    let file = (1u16, two().encode());
    let seen = |c: Corruption| (2u16, c.encode().to_vec());
    for good in [
        vec![file.clone()],
        vec![file.clone(), seen(finding())],
        vec![file.clone(), (0x8000, vec![9])],
    ] {
        assert!(decoded(false, &good).is_ok(), "{good:?}");
    }
    let mut unranged = two();
    unranged.range = None;
    let mut first_elsewhere = two();
    first_elsewhere.generation = 1;
    first_elsewhere.range = Some(((0, 11), (1, 20)));
    let mut last_elsewhere = two();
    last_elsewhere.range = Some(((0, 11), (1, 20)));
    let of = |f| Corruption::File { file: f, epoch: 2 };
    for bad in [
        vec![],
        vec![seen(finding())],
        vec![file.clone(), file.clone()],
        vec![file.clone(), seen(finding()), seen(finding())],
        vec![(1, two().encode()[..79].to_vec())],
        vec![(1, unranged.encode())],
        vec![(1, first_elsewhere.encode())],
        vec![(1, last_elsewhere.encode())],
        vec![(
            1,
            compacted(2, FileClass::Current, (11, 20), &[seg_ref(1)]).encode(),
        )],
        vec![file.clone(), seen(of(seg_ref(3)))],
        vec![file.clone(), seen(of(comp_ref(2)))],
        vec![file.clone(), seen(Corruption::Loss((0, 11)))],
        vec![file.clone(), seen(Corruption::Record(2))],
        vec![file.clone(), (2, vec![1; 23])],
    ] {
        let r = decoded(false, &bad);
        assert!(matches!(r, Err(RecordError::Invalid(_))), "{r:?}: {bad:?}");
    }
    assert_eq!(
        decoded(false, &[file, (3, vec![0; 4])]),
        Err(RecordError::Unsupported(Element::Field {
            entry_type: 0x2B,
            field: 3
        }))
    );
}

#[test]
fn a_skippable_record_of_type_0x2b_is_refused() {
    let r = decoded(true, &[(1, two().encode())]);
    assert!(matches!(r, Err(RecordError::Invalid(_))), "{r:?}");
}

fn file_scoped(first: u64, last: u64) -> Body {
    let mut l = lost(first, first, last, LossCause::Corruption, false);
    l.positions = Some(last - first + 1);
    l.file_id = 90;
    Body::LostRange(l)
}

#[test]
fn a_withdrawal_is_folded_only_where_the_union_of_recorded_losses_holds_every_position() {
    let extends = |identity, first, last| {
        Body::LostRange(lost(identity, first, last, LossCause::Corruption, true))
    };
    let with = |losses: Vec<Body>| {
        let mut b = vec![three_sealed()];
        b.extend(losses);
        fold(b)
    };
    for held in [
        vec![loss(11, 20)],
        vec![loss(11, 14), loss(15, 20)],
        vec![loss(15, 20), loss(11, 14)],
        vec![loss(11, 14), extends(11, 15, 20)],
        vec![loss(5, 16), loss(13, 25)],
    ] {
        let mut c = with(held);
        assert!(c.losses_hold(&two()));
        c.apply(&next(&c, withdraw(two()), false)).unwrap();
        assert!(c.is_withdrawn(seg_ref(2)));
    }
    for short in [
        vec![],
        vec![loss(12, 20)],
        vec![loss(11, 14), loss(16, 20)],
        vec![loss(11, 19)],
        // One identity, whose widened range holds the segment and whose records do not.
        vec![loss(11, 14), extends(11, 16, 20)],
        vec![file_scoped(11, 20)],
        vec![loss(11, 14), file_scoped(15, 20)],
    ] {
        let c = with(short);
        assert!(!c.losses_hold(&two()));
        assert_refused(&c, withdraw(two()));
    }
}

fn closed(outcome: u8, identity: u64, first: u64, last: u64) -> Body {
    Body::Acknowledgement(Acknowledgement {
        losses: vec![AckedLoss {
            identity: (0, identity),
            first: (0, first),
            last: (0, last),
        }],
        outcome: Some(outcome),
        restored: (outcome == OUTCOME_RESTORED).then_some(last - first + 1),
        ..Acknowledgement::default()
    })
}

/// Q-13093.
#[test]
fn a_loss_closed_as_restored_under_its_identity_holds_nothing_until_a_later_loss_meets_the_closing()
{
    let restored = |identity, first, last| closed(OUTCOME_RESTORED, identity, first, last);
    let with = |more: Vec<Body>| fold([vec![three_sealed()], more].concat());
    for more in [
        vec![loss(11, 20), restored(11, 11, 20)],
        vec![loss(11, 14), loss(15, 20), restored(11, 11, 14)],
        vec![loss(11, 14), loss(15, 20), restored(15, 11, 20)],
    ] {
        let c = with(more);
        assert!(!c.losses_hold(&two()));
        assert_refused(&c, withdraw(two()));
    }
    for more in [
        vec![loss(11, 20), restored(11, 11, 20), loss(11, 20)],
        vec![loss(11, 20), restored(11, 11, 20), loss(18, 25)],
        // Not the whole of the record, or not of its identity.
        vec![loss(11, 20), restored(11, 11, 19)],
        vec![loss(11, 20), restored(5, 1, 30)],
        vec![loss(11, 20), closed(OUTCOME_RESEND_ENDED, 11, 11, 20)],
        vec![loss(11, 20), closed(OUTCOME_OPERATOR, 11, 11, 20)],
    ] {
        let mut c = with(more);
        assert!(c.losses_hold(&two()));
        c.apply(&next(&c, withdraw(two()), false)).unwrap();
    }
}

#[test]
fn losses_hold_no_range_of_two_generations() {
    let mut d = two();
    d.range = Some(((0, 5), (1, 3)));
    let mut l = lost(0, 0, 9, LossCause::Corruption, false);
    (l.identity.0, l.first.0, l.last.0) = (1, 1, 1);
    let mut across = l.clone();
    (across.identity, across.first, across.last) = ((0, 5), (0, 5), (1, 3));
    for l in [l, across] {
        let c = fold(vec![Body::Sealed(vec![d.clone()]), Body::LostRange(l)]);
        assert!(!c.losses_hold(&d));
    }
}

/// Each kind of record that can name segment 2.
fn naming_two() -> Vec<(&'static str, Body)> {
    let mut cut = two();
    cut.range = Some(((0, 11), (0, 18)));
    let published = |published| {
        Body::Publish(Publish {
            published,
            ..Publish::default()
        })
    };
    let restore = RestoreRecord {
        file_losses: Vec::new(),
        file_loss_acks: Vec::new(),
        log_loss_acks: Vec::new(),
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
        files: vec![RestoredFile {
            description: two(),
            tier: Tier::Hot,
            copy: DeepCopy {
                size: 4096,
                sha256: [7; 32],
                restatement: 0,
            },
        }],
        drill: false,
    };
    vec![
        ("sealed", Body::Sealed(vec![two()])),
        ("published", published(vec![two()])),
        (
            "retired",
            Body::Publish(Publish {
                retired: vec![two()],
                ..Publish::default()
            }),
        ),
        ("an input", merged(100, (1, 20), &[1, 2])),
        (
            "left out",
            Body::Publish(Publish {
                published: vec![compacted(100, FileClass::Current, (1, 10), &[seg_ref(1)])],
                left_out: vec![LeftOut {
                    generation: 0,
                    file_id: 2,
                    positions: 3,
                }],
                ..Publish::default()
            }),
        ),
        ("quarantined", quarantine(two())),
        ("copied to deep", copy(two(), Tier::Deep)),
        ("copied to cold", copy(two(), Tier::Cold)),
        ("released", residence(two(), RELEASED_NO_COPY)),
        ("released with a copy", residence(two(), RELEASED_DEEP)),
        ("moved to cold", residence(two(), RESIDES_COLD)),
        ("moved to hot", residence(two(), RESIDES_HOT)),
        (
            "restated",
            Body::Acknowledgement(Acknowledgement {
                outcome: Some(OUTCOME_REBUILT_IN_PLACE),
                restated: Some(Restated {
                    restatement: 1,
                    description: cut,
                }),
                ..Acknowledgement::default()
            }),
        ),
        ("restored", restore.to_body()),
    ]
}

fn record_for(c: &Catalogue, b: Body, carried: bool) -> Record {
    let mut r = next(c, b, carried);
    if r.body.record_type() == record_type::RESTORE {
        r.generation = 1;
    }
    r
}

#[test]
fn a_withdrawn_file_ref_is_never_listed_again() {
    let c = withdrawn();
    for (what, b) in naming_two() {
        let mut after = c.clone();
        let got = after.apply(&record_for(&c, b, false));
        assert!(
            matches!(got, Err(CatalogueError::Withdrawn { file, .. }) if file == seg_ref(2)),
            "{what}: {got:?}"
        );
        assert_eq!(after, c, "{what}");
    }
}

#[test]
fn a_withdrawn_segment_stays_named_and_in_the_id_floor() {
    let mut c = fold(vec![three_sealed(), loss(21, 30)]);
    c.apply(&next(&c, withdraw(segment(3, 21, 30)), false))
        .unwrap();
    assert!(c.files().any(|e| e.description.file_ref() == seg_ref(3)));
    assert_eq!(c.id_floor(kind::LOG_SEGMENT), 3);
}

#[test]
fn a_carried_record_naming_a_withdrawn_segment_leaves_it_withdrawn() {
    let c = withdrawn();
    for (what, b) in naming_two() {
        let b = match b {
            // Described as the withdrawal does.
            Body::Acknowledgement(mut a) => {
                a.restated = a.restated.map(|r| Restated {
                    description: two(),
                    ..r
                });
                Body::Acknowledgement(a)
            }
            b => b,
        };
        let mut after = c.clone();
        after
            .apply(&record_for(&c, b, true))
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        let e = after.file(seg_ref(2)).unwrap();
        assert_eq!(e.withdrawn, Some(5), "{what}");
        assert!(!e.is_live(), "{what}");
        assert!(e.verified.is_empty() && e.deep.is_none(), "{what}");
        assert_eq!(e.deep_verified_at, None, "{what}");
        assert!(after.quarantined().is_empty(), "{what}");
        assert!(!after.damaged_on_hot(seg_ref(2)), "{what}");
    }
    let restated = |restatement| {
        Body::Acknowledgement(Acknowledgement {
            outcome: Some(OUTCOME_REBUILT_IN_PLACE),
            restated: Some(Restated {
                restatement,
                description: two(),
            }),
            ..Acknowledgement::default()
        })
    };
    let mut after = c.clone();
    for (restatement, kept) in [(2, 2), (1, 2), (3, 3)] {
        after
            .apply(&next(&after, restated(restatement), true))
            .unwrap();
        assert_eq!(after.file(seg_ref(2)).unwrap().restatement, kept);
    }
    let mut other = two();
    other.hash = [9; 32];
    for b in [
        Body::Sealed(vec![other.clone()]),
        quarantine(other.clone()),
        copy(other, Tier::Deep),
    ] {
        assert_eq!(
            c.check(&next(&c, b, true)),
            Err(CatalogueError::Conflict(seg_ref(2)))
        );
    }
}

/// Q-13089.
#[test]
fn a_carried_withdrawal_needs_neither_its_losses_nor_its_listing_but_the_same_description() {
    let empty = Catalogue::new();
    let mut c = empty.clone();
    c.apply(&next(&empty, withdraw(two()), true)).unwrap();
    assert!(c.is_withdrawn(seg_ref(2)));
    assert_eq!(c.file(seg_ref(2)).unwrap().published, None);
    assert_eq!(c.id_floor(kind::LOG_SEGMENT), 2);

    let mut fresh = Catalogue::replay_valid(&records(vec![withdraw(two())])).unwrap();
    assert!(
        fresh.is_withdrawn(seg_ref(2)),
        "among a damaged image's records"
    );
    fresh
        .apply(&next(&fresh, Body::Sealed(vec![two()]), true))
        .unwrap();
    assert!(fresh.is_withdrawn(seg_ref(2)));

    let listed = fold(vec![three_sealed()]);
    let mut other = two();
    other.range = Some(((0, 11), (0, 19)));
    assert_eq!(
        listed.check(&next(&listed, withdraw(other), true)),
        Err(CatalogueError::Conflict(seg_ref(2)))
    );
}

#[test]
fn a_withdrawal_of_an_unlisted_released_retired_or_compacted_segment_is_refused() {
    let base = || vec![three_sealed(), loss(1, 40)];
    let after = |b: Vec<Body>| {
        let mut v = base();
        v.extend(b);
        fold(v)
    };
    let c = after(vec![]);
    assert_refused(&c, withdraw(segment(4, 31, 40)));
    let mut other = two();
    other.hash = [9; 32];
    assert_eq!(
        c.check(&next(&c, withdraw(other), false)),
        Err(CatalogueError::Conflict(seg_ref(2)))
    );
    for by in [RELEASED_NO_COPY, RELEASED_DEEP] {
        let c = after(vec![copy(two(), Tier::Deep), residence(two(), by)]);
        assert_refused(&c, withdraw(two()));
    }
    let retire = |d| {
        Body::Publish(Publish {
            retired: vec![d],
            ..Publish::default()
        })
    };
    assert_refused(&after(vec![retire(two())]), withdraw(two()));
    let compaction = || merged(100, (1, 20), &[1, 2]);
    assert_refused(&after(vec![compaction()]), withdraw(two()));
    let retired = compacted(100, FileClass::Current, (1, 20), &[seg_ref(1), seg_ref(2)]);
    assert_refused(&after(vec![compaction(), retire(retired)]), withdraw(two()));
}

#[test]
fn the_same_withdrawal_twice_changes_nothing() {
    let c = withdrawn();
    let twice = SegmentWithdrawn {
        file: two(),
        finding: Some(finding()),
    };
    for carried in [false, true] {
        let mut after = c.clone();
        after.apply(&next(&c, twice.to_body(), carried)).unwrap();
        let mut empty = c.clone();
        empty.apply(&next(&c, Body::Empty, carried)).unwrap();
        assert_eq!(after, empty);
    }
}

#[test]
fn a_withdrawal_clears_the_finding_the_copy_and_the_verified_marks_and_leaves_the_finding_unseen() {
    let mut c = fold(vec![
        three_sealed(),
        quarantine(two()),
        copy(two(), Tier::Deep),
        copy(two(), Tier::Cold),
        loss(11, 20),
    ]);
    let e = c.file(seg_ref(2)).unwrap();
    assert!(e.deep.is_some() && e.deep_verified_at.is_some() && e.verified.len() == 2);
    assert!(c.quarantined().contains_key(&seg_ref(2)));
    let w = SegmentWithdrawn {
        file: two(),
        finding: Some(finding()),
    };
    c.apply(&next(&c, w.to_body(), false)).unwrap();
    let e = c.file(seg_ref(2)).unwrap();
    assert!(e.verified.is_empty());
    assert_eq!((&e.deep, e.deep_verified_at), (&None, None));
    assert!(c.quarantined().is_empty());
    assert!(!c.damaged_on_hot(seg_ref(2)));
    assert!(c.cleared(&finding()));
    assert!(c.corruptions().any(|(f, seen)| f == finding() && !seen));
    assert!(c.seen().is_empty());
}

#[test]
fn rule_2_and_c_g_pass_a_withdrawn_segment() {
    let mut c = withdrawn();
    let run = |id, range, seg| merged(id, range, &[seg]);
    c.apply(&next(&c, run(100, (1, 10), 1), false)).unwrap();
    assert_eq!(compacted_through(&c), BTreeMap::from([(0, 10)]));
    c.apply(&next(&c, run(101, (21, 30), 3), false)).unwrap();
    assert_eq!(judge(&c), Judgement::Holds);
    assert_eq!(compacted_through(&c), BTreeMap::from([(0, 30)]));

    let skipped = fold(vec![
        three_sealed(),
        run(100, (1, 10), 1),
        run(101, (21, 30), 3),
    ]);
    assert!(matches!(judge(&skipped), Judgement::Broken(b) if b.rule == 2));
}

/// Q-13092, Q-13093.
#[test]
fn rule_2_names_the_first_skipped_segment_that_losses_do_not_hold() {
    let skipped = |more: Vec<Body>| {
        let sealed = vec![
            segment(1, 1, 10),
            two(),
            segment(3, 21, 30),
            segment(4, 31, 40),
        ];
        let mut b = vec![Body::Sealed(sealed)];
        b.extend(more);
        b.push(merged(100, (1, 10), &[1]));
        b.push(merged(101, (31, 40), &[4]));
        match judge(&fold(b)) {
            Judgement::Broken(b) => Some((b.rule, b.file)),
            _ => None,
        }
    };
    assert_eq!(skipped(vec![loss(11, 20), loss(21, 30)]), None);
    assert_eq!(skipped(vec![loss(11, 20)]), Some((2, seg_ref(3))));
    assert_eq!(skipped(vec![loss(21, 30)]), Some((2, seg_ref(2))));
    let restored = closed(OUTCOME_RESTORED, 11, 11, 20);
    assert_eq!(
        skipped(vec![loss(11, 20), loss(21, 30), restored]),
        Some((2, seg_ref(2)))
    );
}

#[test]
fn the_release_count_leaves_out_a_withdrawn_segment() {
    let mut bodies: Vec<Body> = withdrawn_records().into_iter().map(|r| r.body).collect();
    let holders = [
        compacted(100, FileClass::Current, (1, 10), &[seg_ref(1)]),
        compacted(101, FileClass::Current, (21, 30), &[seg_ref(3)]),
    ];
    bodies.push(merged(100, (1, 10), &[1]));
    bodies.push(merged(101, (21, 30), &[3]));
    let mut k = case();
    k.c = fold(bodies);
    k.expected = expected_positions(&k.c, 0);
    assert_eq!(k.expected, 20);
    k.written_at = BTreeMap::from([(6, PUBLISHED_AT), (7, PUBLISHED_AT)]);
    k.local = BTreeSet::from([1, 3, 4]);
    k.evidence = Default::default();
    for h in &holders {
        let key = (h.file_ref(), h.hash);
        k.evidence.at_publish.insert(key);
        k.evidence.device.insert(
            key,
            ReadBack {
                started_at: k.clocks.now - DAY / 2,
                cache_dropped: true,
                matched: true,
            },
        );
    }
    assert_eq!(check(&k, 1), Ok((0, 1)));
    k.local.remove(&1);
    assert_eq!(check(&k, 3), Ok((0, 3)), "a segment above it");
}

#[test]
fn a_withdrawal_appended_to_a_manifest_reads_back_and_refuses_what_the_fold_refuses() {
    let written = withdrawn_records();
    let fs = fs_with(&manifest_bytes(&written[..4]));
    let open = || match Appender::open(&fs, &dir(), STORE_ID, 0).unwrap() {
        Opened::Ready(m) => m,
        _ => panic!("a whole manifest"),
    };
    let mut m = open();
    m.append(written[4].body.clone(), T0).unwrap();
    assert!(m.catalogue().is_withdrawn(seg_ref(2)));
    assert!(m.append(Body::Sealed(vec![two()]), T0).is_err());
    drop(m);
    let m = open();
    assert!(m.catalogue().is_withdrawn(seg_ref(2)));
    assert_eq!(m.catalogue().live().count(), 2);
}

proptest! {
    /// Losses of a few identities, some about a file, some in another generation, against a scan by position.
    #[test]
    fn the_folds_union_of_losses_equals_a_check_of_each_position(
        losses in proptest::collection::vec(
            (0u64..4, 5u64..26, 0u64..9, prop::bool::weighted(0.15), prop::bool::weighted(0.15)),
            0..8,
        ),
        first in 8u64..18,
        len in 0u64..7,
    ) {
        let target = segment(2, first, first + len);
        let mut bodies = vec![Body::Sealed(vec![target.clone()])];
        let mut held = BTreeSet::new();
        for (identity, a, n, of_file, elsewhere) in losses {
            let mut l = lost(identity, a, a + n, LossCause::Corruption, false);
            if elsewhere {
                (l.identity.0, l.first.0, l.last.0) = (1, 1, 1);
            }
            if of_file {
                l.positions = Some(1);
            }
            if !of_file && !elsewhere {
                held.extend(a..=a + n);
            }
            bodies.push(Body::LostRange(l));
        }
        let c = fold(bodies);
        let naive = (first..=first + len).all(|p| held.contains(&p));
        prop_assert_eq!(c.losses_hold(&target), naive);
        prop_assert_eq!(c.check(&next(&c, withdraw(target), false)).is_ok(), naive);
    }
}
