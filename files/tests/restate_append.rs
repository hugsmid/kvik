//! The writer's append of `0x24` outcome 6 and the fold's rules for it: the counter only rises (IG-14), no copy
//! record or verified tier but hot survives it (IG-10), a counted segment is never restated (IG-11), a deep copy
//! names the entry's restatement (IG-15), and every later record carries the new description (IG-8). The append
//! under crashes and a failed sync (self-repair Amendment 2, A2.4 R6, A2.7).

mod support;

use std::io;

use kvik_files::appender::{AppendError, Appender, Opened};
use kvik_files::catalogue::{Catalogue, CatalogueError, Tier};
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileClass, FileDescription};
use kvik_files::image::read;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{
    Acknowledgement, Body, OUTCOME_REBUILT_IN_PLACE, Publish, Record, Restated,
};
use kvik_files::residence::{RESIDES_COLD, Residence};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::fs::{FaultOp, MemFs};
use proptest::prelude::*;
use support::*;

/// Version `v` of segment 1: 0 as sealed, then narrower ranges with their own hashes; 3 is not inside 0.
fn version(v: u8) -> FileDescription {
    let (a, z) = [(1, 10), (1, 8), (2, 8), (3, 12)][usize::from(v)];
    let mut d = segment(1, a, z);
    if v > 0 {
        d.hash[30] = v;
    }
    d
}

fn rec(epoch: u64, body: Body) -> Record {
    Record::new(epoch, 0, T0 + epoch as i64, body)
}

fn quarantine_body(d: FileDescription) -> Body {
    Quarantine {
        file: d,
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    }
    .to_body()
}

fn copy_body(d: FileDescription, tier: Tier, restatement: u32) -> Body {
    CopyVerified {
        file: d,
        tier,
        copy: DeepCopy {
            size: 4096,
            sha256: [7; 32],
            restatement,
        },
    }
    .to_body()
}

fn restate_body(d: FileDescription, restatement: u32, finding: Option<u64>) -> Body {
    Body::Acknowledgement(Acknowledgement {
        outcome: Some(OUTCOME_REBUILT_IN_PLACE),
        seen: finding
            .map(|epoch| Corruption::File {
                file: d.file_ref(),
                epoch,
            })
            .into_iter()
            .collect(),
        restated: Some(Restated {
            restatement,
            description: d,
        }),
        ..Acknowledgement::default()
    })
}

/// Segments 1 and 2 sealed; segment 1 quarantined at epoch 2.
fn base() -> Vec<Record> {
    vec![
        rec(1, Body::Sealed(vec![version(0), segment(2, 11, 20)])),
        rec(2, quarantine_body(version(0))),
    ]
}

fn appender(fs: &MemFs) -> Appender {
    match Appender::open(fs, &dir(), STORE_ID, 0).unwrap() {
        Opened::Ready(a) => *a,
        Opened::Corrupt(_) => panic!("corrupt"),
    }
}

fn finding() -> Corruption {
    Corruption::File {
        file: seg_ref(1),
        epoch: 2,
    }
}

#[test]
fn the_writer_appends_the_entrys_restatement_plus_one_and_the_fold_takes_the_new_description() {
    let fs = fs_with(&manifest_bytes(&base()));
    let mut m = appender(&fs);
    assert_eq!(m.restate(version(1), Some(2), T0).unwrap(), 1);
    let e = m.catalogue().file(seg_ref(1)).unwrap();
    assert_eq!((&e.description, e.restatement), (&version(1), 1));
    assert!(!m.catalogue().quarantined().contains_key(&seg_ref(1)));
    // Cleared, not seen: the finding stays for an operator to see.
    assert!(!m.catalogue().seen().contains(&finding()));
    assert_eq!(m.restate(version(2), None, T0).unwrap(), 2);
    assert_eq!(m.catalogue().file(seg_ref(1)).unwrap().restatement, 2);
}

#[test]
fn a_restatement_only_rises() {
    let mut c = Catalogue::replay(&base()).unwrap();
    c.apply(&rec(3, restate_body(version(1), 5, Some(2))))
        .unwrap();
    for (epoch, r) in [(4, 5), (5, 4), (6, 0)] {
        assert_eq!(
            c.apply(&rec(epoch, restate_body(version(1), r, None))),
            Err(CatalogueError::Restated {
                file: seg_ref(1),
                why: "a restatement not above the entry's"
            }),
            "restatement {r} after 5"
        );
    }
    // A parser accepts any higher value (Q-10991); the writer then adds one, and refuses at the counter's end
    // without writing anything or faulting.
    let mut records = base();
    records.push(rec(3, restate_body(version(1), u32::MAX - 1, Some(2))));
    let fs = fs_with(&manifest_bytes(&records));
    let mut m = appender(&fs);
    assert_eq!(m.restate(version(2), None, T0).unwrap(), u32::MAX);
    let before = fs.read(&manifest_path()).unwrap();
    assert_eq!(
        m.restate(version(2), None, T0).unwrap_err().to_string(),
        AppendError::Catalogue(CatalogueError::Restated {
            file: seg_ref(1),
            why: "no restatement is left"
        })
        .to_string()
    );
    assert_eq!(fs.read(&manifest_path()).unwrap(), before);
    assert!(!m.is_faulted());
    assert_eq!(
        m.catalogue().file(seg_ref(1)).unwrap().restatement,
        u32::MAX
    );
}

#[test]
fn the_restated_file_keeps_no_copy_record() {
    let mut records = base();
    records.push(rec(3, copy_body(version(0), Tier::Deep, 0)));
    records.push(rec(4, copy_body(version(0), Tier::Hot, 0)));
    let c = Catalogue::replay(&records).unwrap();
    let e = c.file(seg_ref(1)).unwrap();
    assert!(e.deep.is_some() && e.verified.contains(&Tier::Deep));
    records.push(rec(5, restate_body(version(1), 1, Some(2))));
    let c = Catalogue::replay(&records).unwrap();
    let e = c.file(seg_ref(1)).unwrap();
    assert_eq!(e.deep, None);
    assert_eq!(e.verified.iter().copied().collect::<Vec<_>>(), [Tier::Hot]);
    // The other segment keeps what it had.
    assert_eq!(c.file(seg_ref(2)).unwrap().restatement, 0);
}

#[test]
fn a_segment_a_compacted_file_counts_is_never_restated() {
    let comp = compacted(5, FileClass::Current, (1, 10), &[seg_ref(1)]);
    let mut records = base();
    records.push(rec(
        3,
        Body::Publish(Publish {
            published: vec![comp.clone()],
            layouts: vec![layout_of(&comp)],
            ..Publish::default()
        }),
    ));
    let c = Catalogue::replay(&records).unwrap();
    assert!(c.file(seg_ref(1)).unwrap().is_live());
    assert_eq!(
        c.check(&rec(4, restate_body(version(1), 1, Some(2)))),
        Err(CatalogueError::Restated {
            file: seg_ref(1),
            why: "a segment a compacted file counts"
        })
    );
    // Segment 2, which no compacted file counts, may be.
    let mut two = segment(2, 12, 20);
    two.hash[30] = 9;
    c.check(&rec(4, restate_body(two, 1, None))).unwrap();
}

#[test]
fn a_segment_a_retired_compacted_file_counted_is_never_restated() {
    // Q-11841: a merge that retires the compacted file leaves the segment counted.
    let a = compacted(5, FileClass::Current, (1, 10), &[seg_ref(1)]);
    let b = compacted(6, FileClass::Current, (1, 10), &[comp_ref(5)]);
    let publish = |d: &FileDescription, retired: Vec<FileDescription>| {
        Body::Publish(Publish {
            published: vec![d.clone()],
            layouts: vec![layout_of(d)],
            retired,
            ..Publish::default()
        })
    };
    let mut records = base();
    records.push(rec(3, publish(&a, vec![])));
    records.push(rec(4, publish(&b, vec![a.clone()])));
    let c = Catalogue::replay(&records).unwrap();
    assert!(!c.file(comp_ref(5)).unwrap().is_live());
    assert_eq!(
        c.check(&rec(5, restate_body(version(1), 1, Some(2)))),
        Err(CatalogueError::Restated {
            file: seg_ref(1),
            why: "a segment a compacted file counts"
        })
    );
}

#[test]
fn a_copy_record_built_before_a_restatement_is_refused() {
    let mut records = base();
    records.push(rec(3, restate_body(version(1), 1, Some(2))));
    let c = Catalogue::replay(&records).unwrap();
    for r in [0, 2] {
        assert_eq!(
            c.check(&rec(4, copy_body(version(1), Tier::Deep, r))),
            Err(CatalogueError::Conflict(seg_ref(1))),
            "restatement {r}"
        );
    }
    let mut c2 = c.clone();
    c2.apply(&rec(4, copy_body(version(1), Tier::Deep, 1)))
        .unwrap();
    assert_eq!(
        c2.file(seg_ref(1))
            .unwrap()
            .deep
            .as_ref()
            .unwrap()
            .restatement,
        1
    );
}

#[test]
fn a_refused_restatement_names_its_rule() {
    let c = Catalogue::replay(&base()).unwrap();
    let why = |d: FileDescription| match c.check(&rec(3, restate_body(d, 1, None))) {
        Err(CatalogueError::Restated { why, .. }) => why,
        other => panic!("{other:?}"),
    };
    assert_eq!(why(version(3)), "a range not inside the entry's");
    assert_eq!(why(segment(9, 1, 2)), "not a listed, live file");
    let mut other_kind = compacted(5, FileClass::Current, (1, 10), &[seg_ref(1)]);
    let mut c2 = c.clone();
    c2.apply(&rec(
        3,
        Body::Publish(Publish {
            published: vec![other_kind.clone()],
            layouts: vec![layout_of(&other_kind)],
            ..Publish::default()
        }),
    ))
    .unwrap();
    other_kind.range = Some(((0, 2), (0, 9)));
    assert!(matches!(
        c2.check(&rec(4, restate_body(other_kind, 1, None))),
        Err(CatalogueError::Restated {
            why: "not a log segment",
            ..
        })
    ));
    let mut regenerated = version(1);
    regenerated.generation = 1;
    assert_eq!(
        c.check(&rec(3, restate_body(regenerated, 1, None))),
        Err(CatalogueError::Conflict(seg_ref(1)))
    );
}

// --- the append under faults ---

fn expect_old(m: &Appender) {
    let e = m.catalogue().file(seg_ref(1)).unwrap();
    assert_eq!((&e.description, e.restatement), (&version(0), 0));
    assert!(m.catalogue().quarantined().contains_key(&seg_ref(1)));
}

fn expect_new(m: &Appender) {
    let e = m.catalogue().file(seg_ref(1)).unwrap();
    assert_eq!((&e.description, e.restatement), (&version(1), 1));
    assert!(!m.catalogue().quarantined().contains_key(&seg_ref(1)));
}

#[test]
fn a_crash_at_any_operation_of_the_restatement_leaves_the_old_entry_or_the_new_one_whole() {
    let fs = fs_with(&manifest_bytes(&base()));
    let mut m = appender(&fs);
    fs.clear_ops();
    m.restate(version(1), Some(2), T0).unwrap();
    let total = fs.ops().len();
    assert!(total >= 2, "a write and a sync");
    let mut seen = [false; 2];
    for at in 0..=total {
        for how in 0u64..6 {
            let fs = fs_with(&manifest_bytes(&base()));
            let mut m = appender(&fs);
            fs.crash_after(at);
            let acked = m.restate(version(1), Some(2), T0).is_ok();
            drop(m);
            match how {
                0 => fs.restart(),
                1 => fs.power_loss(),
                s => fs.power_loss_partial(s),
            }
            fs.restart();
            let m = appender(&fs);
            let restated = m.catalogue().file(seg_ref(1)).unwrap().restatement == 1;
            if restated {
                expect_new(&m);
            } else {
                assert!(
                    !acked,
                    "an acknowledged restatement was lost at op {at}, how {how}"
                );
                expect_old(&m);
            }
            seen[usize::from(restated)] = true;
            // The start's repair is durable and the next append continues above it.
            drop(m);
            fs.power_loss();
            let mut m = appender(&fs);
            assert_eq!(
                m.catalogue().file(seg_ref(1)).unwrap().restatement,
                u32::from(restated)
            );
            m.append(Body::Empty, T0).unwrap();
        }
    }
    assert_eq!(seen, [true, true], "both ends reached");
}

#[test]
fn a_failed_sync_of_the_restatement_faults_the_manifest_and_the_next_start_decides_from_the_file() {
    let fs = fs_with(&manifest_bytes(&base()));
    let mut m = appender(&fs);
    fs.fail_nth(FaultOp::Sync, "MANIFEST", 0, io::ErrorKind::Other);
    assert!(matches!(
        m.restate(version(1), Some(2), T0),
        Err(AppendError::Io(_))
    ));
    assert!(m.is_faulted());
    // Not applied in memory: nothing acts on the new description before its record is synced (IG-4, IG-9).
    expect_old(&m);
    assert!(matches!(
        m.restate(version(1), Some(2), T0),
        Err(AppendError::ReadOnly)
    ));
    drop(m);
    // The record is in the page cache: a start writes it again and syncs it.
    fs.restart();
    let m = appender(&fs);
    expect_new(&m);
    drop(m);
    fs.power_loss();
    expect_new(&appender(&fs));
    // Lost before any start: the old entry, whole.
    let fs = fs_with(&manifest_bytes(&base()));
    let mut m = appender(&fs);
    fs.fail_nth(FaultOp::Sync, "MANIFEST", 0, io::ErrorKind::Other);
    assert!(m.restate(version(1), Some(2), T0).is_err());
    drop(m);
    fs.power_loss();
    fs.restart();
    expect_old(&appender(&fs));
}

#[test]
fn a_restatement_read_back_from_the_file_folds_as_appended() {
    let fs = fs_with(&manifest_bytes(&base()));
    let mut m = appender(&fs);
    m.restate(version(1), Some(2), T0).unwrap();
    m.append(copy_body(version(1), Tier::Deep, 1), T0).unwrap();
    let bytes = fs.read(&manifest_path()).unwrap();
    let back: Vec<Record> = read(&bytes, &STORE_ID)
        .unwrap()
        .records()
        .cloned()
        .collect();
    assert_eq!(&Catalogue::replay(&back).unwrap(), m.catalogue());
    let again = appender(&fs);
    assert_eq!(again.catalogue(), m.catalogue());
}

// --- IG-8: interleavings ---

#[derive(Clone, Debug)]
enum Op {
    Quarantine(u8),
    Copy(u8, Tier, u32),
    Residence(u8),
    Retire(u8),
    Restate(u8, u32),
}

fn op() -> impl Strategy<Value = Op> {
    let v = 0u8..4;
    prop_oneof![
        v.clone().prop_map(Op::Quarantine),
        (
            v.clone(),
            prop_oneof![Just(Tier::Deep), Just(Tier::Hot)],
            0u32..4
        )
            .prop_map(|(v, t, r)| Op::Copy(v, t, r)),
        v.clone().prop_map(Op::Residence),
        v.clone().prop_map(Op::Retire),
        (v, 0u32..4).prop_map(|(v, r)| Op::Restate(v, r)),
    ]
}

impl Op {
    fn version(&self) -> u8 {
        match self {
            Op::Quarantine(v)
            | Op::Copy(v, ..)
            | Op::Residence(v)
            | Op::Retire(v)
            | Op::Restate(v, _) => *v,
        }
    }

    fn body(&self, epoch: u64) -> Body {
        let d = version(self.version());
        match *self {
            Op::Quarantine(_) => quarantine_body(d),
            Op::Copy(_, t, r) => copy_body(d, t, r),
            Op::Residence(_) => Residence {
                segments: vec![d],
                residence: RESIDES_COLD,
            }
            .to_body(),
            Op::Retire(_) => {
                let comp = compacted(100 + epoch, FileClass::Current, (1, 10), &[seg_ref(1)]);
                Body::Publish(Publish {
                    published: vec![comp.clone()],
                    layouts: vec![layout_of(&comp)],
                    retired: vec![d],
                    ..Publish::default()
                })
            }
            Op::Restate(_, r) => restate_body(d, r, None),
        }
    }
}

proptest! {
    #[test]
    fn every_later_record_for_a_rebuilt_segment_carries_its_new_description(
        ops in proptest::collection::vec(op(), 1..24),
    ) {
        let mut c = Catalogue::replay(&base()).unwrap();
        let mut accepted = base();
        let mut current = version(0);
        let mut restatement = 0u32;
        let mut counted = false;
        for (i, o) in ops.iter().enumerate() {
            let epoch = 3 + i as u64;
            let r = rec(epoch, o.body(epoch));
            let carried = version(o.version());
            let live = c.file(seg_ref(1)).is_some_and(|e| e.is_live());
            let got = c.apply(&r);
            if carried != current && !matches!(o, Op::Restate(..)) {
                // The old (or any other) description after a restatement is a conflict, never applied.
                prop_assert!(got.is_err(), "{o:?} carried a description not the entry's");
                continue;
            }
            match o {
                Op::Restate(_, r) => {
                    let (a, z) = (carried.range.unwrap(), current.range.unwrap());
                    let ok = live && !counted && *r > restatement && z.0 <= a.0 && a.1 <= z.1;
                    prop_assert_eq!(got.is_ok(), ok, "{:?}", o);
                    if ok {
                        current = carried;
                        restatement = *r;
                    }
                }
                Op::Quarantine(_) if live => prop_assert!(got.is_ok(), "{:?}", o),
                Op::Copy(_, Tier::Deep, r) if live => {
                    prop_assert_eq!(got.is_ok(), *r == restatement, "{:?}", o)
                }
                Op::Retire(_) if got.is_ok() => counted = true,
                _ => {}
            }
            if got.is_ok() {
                accepted.push(r);
            }
            let e = c.file(seg_ref(1)).unwrap();
            prop_assert_eq!((&e.description, e.restatement), (&current, restatement));
        }
        // The records kept replay to the one description.
        prop_assert_eq!(&Catalogue::replay(&accepted).unwrap(), &c);
    }
}

#[test]
fn a_bucket_finding_on_the_old_object_is_settled_by_the_new_copy_record() {
    let bucket = Quarantine {
        file: version(0),
        reason: Reason::LostInBucket,
        copy_tried: CopyTried::None,
    }
    .to_body();
    let mut records = vec![
        rec(1, Body::Sealed(vec![version(0), segment(2, 11, 20)])),
        rec(2, bucket),
        rec(3, restate_body(version(1), 1, None)),
    ];
    let c = Catalogue::replay(&records).unwrap();
    assert!(c.quarantined().contains_key(&seg_ref(1)));
    records.push(rec(4, copy_body(version(1), Tier::Deep, 1)));
    let c = Catalogue::replay(&records).unwrap();
    // A.14: the copy record of the new object is the later `0x27` that settles it; it stays for an operator to see.
    assert!(!c.quarantined().contains_key(&seg_ref(1)));
    let seen: Vec<_> = c.corruptions().map(|(_, seen)| seen).collect();
    assert_eq!(seen, vec![false]);
    let e = c.file(seg_ref(1)).unwrap();
    assert_eq!(e.deep.as_ref().map(|d| d.restatement), Some(1));
    assert!(e.verified.contains(&Tier::Deep));
    records[3] = rec(4, copy_body(version(1), Tier::Deep, 0));
    assert!(Catalogue::replay(&records).is_err());
}
