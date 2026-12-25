//! The manifest rebuild (`spec.md` §7 Manifest; Q-52 (a), Q-103): one corrupt record in turn and pairs of them
//! against the uncorrupted fold, and the kill loop over writing the rebuilt manifest.

mod support;

use kvik_files::appender::{Appender, Opened};
use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::desc::FileDescription;
use kvik_files::image::{ReadError, read};
use kvik_files::rebuild::{
    Finality, Place, RebuildManifestError, encode_manifest, plan, rebuild_manifest,
    replace_manifest,
};
use kvik_files::record::{Body, Record};
use kvik_files::residence::{RESIDES_COLD, RESIDES_HOT, Residence};
use kvik_files::tier::{CopyVerified, DeepCopy, TierGone};
use std::collections::BTreeSet;
use std::sync::Arc;

use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::manifest::{LossCause, read_manifest};
use kvik_log::store::{NewStore, StoreDir};
use proptest::prelude::*;
use support::rebuild::*;
use support::*;

proptest! {
    #[test]
    fn one_corrupt_record_loses_no_file_no_loss_and_no_identity(h in history(), i in any::<prop::sample::Index>()) {
        let h = closed(h);
        let i = i.index(h.records.len() - 1);
        let (_, img) = image_with_corrupt(&h, &[i]);
        prop_assert_eq!(img.corrupt.len(), 1);
        let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
        let want = Catalogue::replay(&h.records).unwrap();
        // Q-13009: a segment whose withdrawal is the corrupt record is listed again.
        let relisted = withdrawn_by(&h.records[i].body);
        prop_assert_eq!(live(&p.catalogue), live(&want).into_iter().chain(relisted).collect());
        prop_assert_eq!(retired(&p.catalogue), &retired(&want) - &relisted.into_iter().collect());
        // Each live file resides where the uncorrupted fold puts it, unless the corrupt record was its own move.
        let own_move: Vec<_> = Residence::from_body(&h.records[i].body)
            .and_then(Result::ok)
            .map(|v| v.segments.iter().map(FileDescription::file_ref).collect())
            .unwrap_or_default();
        for f in live(&want).into_iter().filter(|f| !own_move.contains(f)) {
            prop_assert_eq!(p.catalogue.file(f).unwrap().tier, want.file(f).unwrap().tier, "{:?}", f);
        }
        prop_assert!(p.discard.is_empty());
        prop_assert_eq!(p.unlocated().collect::<Vec<_>>(), relisted.into_iter().collect::<Vec<_>>());
        let rb = p.rebuild_record().unwrap();
        // Counted only where the span's epochs leave room for more than one record (Q-174).
        let s = img.corrupt[0];
        if s.before_epoch.is_some_and(|b| b - s.after_epoch <= 2) {
            prop_assert_eq!(rb.identities_rebuilt, 0);
        }
        prop_assert!(p.undescribed.is_empty());
        prop_assert_eq!(rb.presumed_epoch, s.after_epoch + 1);
        // Every loss keeps its identity and range; only the corrupt record's own facts may differ.
        let (own, acked) = named_by(&h.records[i]);
        prop_assert_eq!(p.catalogue.losses().count(), want.losses().count());
        for l in want.losses() {
            let got = p.catalogue.loss(l.log.as_ref().unwrap().identity);
            prop_assert!(got.is_some(), "loss {:?} lost", l.log.as_ref().unwrap().identity);
            let got = got.unwrap();
            prop_assert_eq!((got.log.as_ref().unwrap().first, got.log.as_ref().unwrap().last), (l.log.as_ref().unwrap().first, l.log.as_ref().unwrap().last));
            if own == Some(l.log.as_ref().unwrap().identity) {
                // An extension record repeats the cause; else a recovery entry gives it, or it is unknown.
                prop_assert!(got.log.as_ref().unwrap().cause == l.log.as_ref().unwrap().cause
                    || matches!(got.log.as_ref().unwrap().cause, LossCause::Unknown | LossCause::TruncatedTail));
            } else {
                prop_assert_eq!(got.log.as_ref().unwrap().cause, l.log.as_ref().unwrap().cause);
            }
            if !acked.contains(&l.log.as_ref().unwrap().identity) {
                prop_assert_eq!(got.acknowledged, l.acknowledged);
            }
        }
        // Every valid record is carried, in order, with its old epoch.
        let carried: Vec<&Record> = p.records.iter().filter(|r| r.old_epoch.is_some()).collect();
        prop_assert_eq!(carried.len(), h.records.len() - 1);
        for (c, o) in carried.iter().zip(h.records.iter().enumerate().filter(|(k, _)| *k != i).map(|(_, r)| r)) {
            prop_assert_eq!(c.old_epoch, Some(o.epoch));
            prop_assert_eq!(&c.body, &o.body);
        }
        // Epochs rise above every old one.
        let top = h.records.last().unwrap().epoch;
        prop_assert!(p.records[0].epoch > top);
        prop_assert!(p.records.windows(2).all(|w| w[0].epoch < w[1].epoch));
        prop_assert_eq!(p.records.last().unwrap().body.clone(), Body::Empty);
    }

    #[test]
    fn a_rebuilt_manifest_is_written_read_back_by_both_readers_and_appended_to(h in history(), i in any::<prop::sample::Index>()) {
        let h = closed(h);
        let i = i.index(h.records.len() - 1);
        let (bytes, _) = image_with_corrupt(&h, &[i]);
        let fs = fs_with(&bytes);
        prop_assert!(matches!(Appender::open(&fs, &dir(), STORE_ID, 0).unwrap(), Opened::Corrupt(_)));
        let (mut app, p) = rebuild_manifest(&fs, &dir(), STORE_ID, state(&h), &FakeVerifier::default(), Finality::Final, NOW).unwrap();
        prop_assert_eq!(app.catalogue(), &p.catalogue);
        prop_assert!(fs.read(&dir().join("MANIFEST.new")).is_none());
        let on_disk = fs.read(&manifest_path()).unwrap();
        prop_assert_eq!(read_manifest(&on_disk, &STORE_ID).unwrap().records.len(), p.records.len());
        // An append after the rename is visible by path (the handle is on the new file).
        app.append(Body::Empty, NOW).unwrap();
        prop_assert_eq!(read(&fs.read(&manifest_path()).unwrap(), &STORE_ID).unwrap().records.len(), p.records.len() + 1);
        // A rebuild of the rebuilt manifest keeps each carried record's first old epoch.
        drop(app);
        let (_, q) = rebuild_manifest(&fs, &dir(), STORE_ID, state(&h), &FakeVerifier::default(), Finality::Final, NOW).unwrap();
        prop_assert_eq!(live(&q.catalogue), live(&p.catalogue));
        for (a, b) in q.records.iter().skip(1).zip(&p.records) {
            prop_assert_eq!(a.old_epoch, Some(b.old_epoch.unwrap_or(b.epoch)));
        }
        prop_assert_eq!(q.catalogue.rebuilds().count(), 2);
    }

    #[test]
    fn two_corrupt_records_lose_no_file_and_no_position_and_count_what_loses_its_identity(
        h in history(), i in any::<prop::sample::Index>(), k in any::<prop::sample::Index>(),
    ) {
        // Two empty records at the end, so that two distinct records with successors can be picked.
        let h = closed(closed(h));
        let n = h.records.len() - 1;
        let i = i.index(n);
        let j = (i + 1 + k.index(n - 1)) % n;
        let (_, img) = image_with_corrupt(&h, &[i.min(j), i.max(j)]);
        let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
        let want = Catalogue::replay(&h.records).unwrap();
        // Unless an intermediate output is described nowhere (Q-175), files are as before the damage.
        // A retired file that both records describing it lost, and that is gone from disk, is simply not known.
        // Q-13009: a segment whose withdrawal is corrupt is listed again, unless its listing is corrupt too.
        let relisted: BTreeSet<_> = [i, j]
            .into_iter()
            .filter_map(|k| withdrawn_by(&h.records[k].body))
            .filter(|f| p.catalogue.file(*f).is_some())
            .collect();
        if p.undescribed.is_empty() {
            prop_assert_eq!(live(&p.catalogue), &live(&want) | &relisted);
            let was = &retired(&want) - &relisted;
            prop_assert!(retired(&p.catalogue).is_subset(&was));
            for f in &was {
                prop_assert!(p.catalogue.file(*f).is_none_or(|e| !e.is_live()));
                prop_assert!(p.catalogue.file(*f).is_some() || !h.files.iter().any(|l| l.description.file_ref() == *f));
            }
        }
        prop_assert!(p.discard.is_empty());
        let mut lost_identity = 0u32;
        // A listed segment on no local path holds its range: its positions are unlocated, not lost.
        let in_relisted = |l: &kvik_files::catalogue::Loss| {
            relisted.iter().any(|f| want.file(*f).unwrap().description.holds(l.log.as_ref().unwrap().first))
        };
        for l in want.losses().filter(|l| !in_relisted(l)) {
            for s in [l.log.as_ref().unwrap().first, l.log.as_ref().unwrap().last] {
                prop_assert!(p.catalogue.loss_holding(s).is_some(), "position {:?} of a loss is not listed", s);
            }
            if p.catalogue.loss(l.log.as_ref().unwrap().identity).is_none() {
                lost_identity += 1;
            }
        }
        prop_assert!(lost_identity <= p.rebuild_record().unwrap().identities_rebuilt);
    }

    #[test]
    fn a_kill_while_writing_a_rebuilt_manifest_leaves_the_old_or_the_new_one(
        h in history(), i in any::<prop::sample::Index>(), at in any::<prop::sample::Index>(), seed in any::<u64>(), how in 0u8..3,
    ) {
        let h = closed(h);
        let i = i.index(h.records.len() - 1);
        let (bytes, _) = image_with_corrupt(&h, &[i]);
        let fs = fs_with(&bytes);
        fs.clear_ops();
        let (_, clean) = rebuild_manifest(&fs, &dir(), STORE_ID, state(&h), &FakeVerifier::default(), Finality::Final, NOW).unwrap();
        let total = fs.ops().len();
        let fs = fs_with(&bytes);
        fs.crash_after(at.index(total + 1));
        let _ = rebuild_manifest(&fs, &dir(), STORE_ID, state(&h), &FakeVerifier::default(), Finality::Final, NOW);
        match how {
            0 => fs.restart(),
            1 => fs.power_loss(),
            _ => fs.power_loss_partial(seed),
        }
        prop_assert!(fs.read(&manifest_path()).is_some(), "MANIFEST is never missing");
        let c = match Appender::open(&fs, &dir(), STORE_ID, 0).unwrap() {
            Opened::Ready(a) => a.catalogue().clone(),
            Opened::Corrupt(_) => {
                let (a, _) = rebuild_manifest(&fs, &dir(), STORE_ID, state(&h), &FakeVerifier::default(), Finality::Final, NOW).unwrap();
                a.catalogue().clone()
            }
        };
        prop_assert!(fs.read(&dir().join("MANIFEST.new")).is_none());
        prop_assert_eq!(c, clean.catalogue);
    }
}

#[test]
fn a_kill_at_every_operation_of_a_rebuild_with_power_loss() {
    let h = closed(play(&[
        Step::Seal {
            len: 6,
            lost: Some(1),
            cause_given: false,
        },
        Step::Seal {
            len: 6,
            lost: None,
            cause_given: false,
        },
        Step::Compact { two: true },
        Step::Seal {
            len: 5,
            lost: None,
            cause_given: false,
        },
        Step::Compact { two: false },
        Step::Merge,
        Step::Acknowledge(0),
    ]));
    for i in 0..h.records.len() - 1 {
        let (bytes, _) = image_with_corrupt(&h, &[i]);
        let fs = fs_with(&bytes);
        fs.clear_ops();
        let (_, clean) = rebuild_manifest(
            &fs,
            &dir(),
            STORE_ID,
            state(&h),
            &FakeVerifier::default(),
            Finality::Final,
            NOW,
        )
        .unwrap();
        let total = fs.ops().len();
        for n in 0..=total {
            for seed in 0..4u64 {
                let fs = fs_with(&bytes);
                fs.crash_after(n);
                let _ = rebuild_manifest(
                    &fs,
                    &dir(),
                    STORE_ID,
                    state(&h),
                    &FakeVerifier::default(),
                    Finality::Final,
                    NOW,
                );
                if seed == 0 {
                    fs.power_loss();
                } else {
                    fs.power_loss_partial(seed);
                }
                let c = match Appender::open(&fs, &dir(), STORE_ID, 0).unwrap() {
                    Opened::Ready(a) => a.catalogue().clone(),
                    Opened::Corrupt(_) => rebuild_manifest(
                        &fs,
                        &dir(),
                        STORE_ID,
                        state(&h),
                        &FakeVerifier::default(),
                        Finality::Final,
                        NOW,
                    )
                    .unwrap()
                    .0
                    .catalogue()
                    .clone(),
                };
                assert_eq!(
                    c, clean.catalogue,
                    "record {i}, crash after {n}, seed {seed}"
                );
            }
        }
    }
}

#[test]
fn two_corrupt_merges_retire_every_input_down_the_chain() {
    // Merge A (compacted 1 and 2 into 3) and merge B (3 and 4 into 5) are both corrupt; a later valid merge retires
    // 5. 3 is named only as 5's input, so its own inputs 1 and 2 are found through its local description.
    let h = closed(play(&[
        Step::Seal {
            len: 4,
            lost: None,
            cause_given: false,
        },
        Step::Compact { two: false },
        Step::Seal {
            len: 4,
            lost: None,
            cause_given: false,
        },
        Step::Compact { two: false },
        Step::Merge,
        Step::Seal {
            len: 4,
            lost: None,
            cause_given: false,
        },
        Step::Compact { two: false },
        Step::Merge,
        Step::Seal {
            len: 4,
            lost: None,
            cause_given: false,
        },
        Step::Compact { two: false },
        Step::Merge,
    ]));
    let merges: Vec<usize> = h
        .records
        .iter()
        .enumerate()
        .filter(|(_, r)| matches!(&r.body, Body::Publish(p) if !p.retired.is_empty()))
        .map(|(k, _)| k)
        .collect();
    assert_eq!(merges.len(), 3);
    let (_, img) = image_with_corrupt(&h, &[merges[0], merges[1]]);
    let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
    let want = Catalogue::replay(&h.records).unwrap();
    assert_eq!(live(&p.catalogue), live(&want));
    assert_eq!(retired(&p.catalogue), retired(&want));
    for f in [comp_ref(1), comp_ref(2), comp_ref(3)] {
        assert!(
            !p.catalogue.file(f).unwrap().is_live(),
            "{f:?} is live beside its replacement"
        );
    }
    // With 3 removed locally as well, nothing describes it: its inputs cannot be followed (Q-175).
    let mut gone = h.clone();
    gone.files
        .retain(|f| f.description.file_ref() != comp_ref(3));
    let (_, img) = image_with_corrupt(&gone, &[merges[0], merges[1]]);
    let p = plan(&input(&img, &gone), &FakeVerifier::default()).unwrap();
    assert_eq!(p.undescribed, vec![comp_ref(3)]);
}

/// Q-871, format A.12 Open: a rebuild stopped between renaming `MANIFEST.new` over `MANIFEST` and its directory sync,
/// then a restart on the same boot. Opening the store syncs its directory before anything is appended, so a later
/// power loss never brings the corrupt manifest back in place of the rebuilt one and the records appended to it.
#[test]
fn opening_the_store_makes_the_rename_of_a_rebuild_stopped_after_it_durable() {
    let (h, i) = lost_record_history();
    let (bytes, _) = image_with_corrupt(&h, &[i]);
    let store = || store_holding(&bytes);
    let rebuild = |fs: &MemFs| {
        rebuild_manifest(
            fs,
            &dir(),
            STORE_ID,
            state(&h),
            &FakeVerifier::default(),
            Finality::Final,
            NOW,
        )
    };
    let ops_to_rename = {
        let (fs, _) = store();
        fs.clear_ops();
        rebuild(&fs).unwrap();
        fs.ops()
            .iter()
            .position(|o| o.op == kvik_log::fs::FaultOp::Rename)
            .unwrap()
            + 1
    };
    for seed in 0..32 {
        let (fs, afs) = store();
        fs.crash_after(ops_to_rename);
        assert!(rebuild(&fs).is_err());
        fs.restart();
        let store = StoreDir::open(afs, &dir(), None).unwrap();
        let Opened::Ready(mut app) = Appender::open(&fs, &dir(), STORE_ID, 0).unwrap() else {
            panic!("the rebuilt manifest reads")
        };
        let appended = app.append(Body::Empty, NOW).unwrap();
        drop((app, store));
        fs.power_loss_partial(seed);
        fs.restart();
        let img = read(&fs.read(&manifest_path()).unwrap(), &STORE_ID).unwrap();
        assert!(!img.is_corrupt(), "seed {seed}");
        assert_eq!(img.last_epoch(), appended, "seed {seed}");
    }
}

fn store_holding(bytes: &[u8]) -> (MemFs, Arc<dyn Fs>) {
    let fs = MemFs::new();
    let afs: Arc<dyn Fs> = Arc::new(fs.clone());
    let new = NewStore {
        store_id: STORE_ID,
        created_at: T0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "kvik test".into(),
    };
    drop(StoreDir::open(afs.clone(), &dir(), Some(&new)).unwrap());
    let f = fs.open(&manifest_path(), OpenMode::ReadWrite).unwrap();
    f.set_len(0).unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_all().unwrap();
    (fs, afs)
}

/// `spec.md` §7 step 4: once `replace_manifest` returns, the rename is durable on its own, whatever opens the manifest
/// next.
#[test]
fn a_replaced_manifest_survives_a_power_loss_with_no_other_directory_sync() {
    let (h, i) = lost_record_history();
    let (bytes, _) = image_with_corrupt(&h, &[i]);
    let new = encode_manifest(&h.records, STORE_ID, 0, T0).unwrap();
    for seed in 0..32 {
        let (fs, _afs) = store_holding(&bytes);
        replace_manifest(&fs, &dir(), &new).unwrap();
        fs.power_loss_partial(seed);
        fs.restart();
        assert_eq!(fs.read(&manifest_path()).unwrap(), new, "seed {seed}");
    }
}

/// Q-7300: such a record, read as invalid, would be the corrupt span the rebuild leaves out.
#[test]
fn rebuild_manifest_refuses_a_manifest_holding_an_undefined_value_and_writes_nothing() {
    let golden = include_bytes!("golden/unknown-lost-scope.manifest");
    let (h, _) = lost_record_history();
    // A corrupt record before the refused one, as a second case: the manifest needs a rebuild and still gets none.
    let mut corrupt = golden.to_vec();
    corrupt[64 + 16 + 30] ^= 1;
    for bytes in [golden.to_vec(), corrupt] {
        let fs = fs_with(&bytes);
        let paths = fs.paths();
        let r = rebuild_manifest(
            &fs,
            &dir(),
            STORE_ID,
            state(&h),
            &FakeVerifier::default(),
            Finality::Final,
            NOW,
        );
        assert!(
            matches!(
                &r,
                Err(RebuildManifestError::Read(ReadError::Unsupported(_)))
            ),
            "{:?}",
            r.err()
        );
        assert!(Appender::open(&fs, &dir(), STORE_ID, 0).is_err());
        assert_eq!(fs.read(&manifest_path()).unwrap(), bytes);
        assert_eq!(fs.paths(), paths);
    }
}

/// Q-10040: a lost `0x22` of a still-local gap segment is restated just before the first carried publish whose
/// `0x8001` entry names it, not before an earlier gap publish over another segment.
#[test]
fn a_lost_seal_of_a_gap_segment_is_restated_before_the_publish_naming_it() {
    use kvik_files::desc::FileClass;
    use kvik_files::rebuild::Place;
    use kvik_files::record::{LeftOut, Publish};
    let segs = [segment(1, 1, 10), segment(2, 11, 20)];
    let holders = [
        compacted(5, FileClass::Current, (1, 10), &[seg_ref(1)]),
        compacted(6, FileClass::Current, (11, 20), &[seg_ref(2)]),
    ];
    let gap_publish = |h: &kvik_files::desc::FileDescription, seg: u64| {
        Body::Publish(Publish {
            published: vec![h.clone()],
            left_out: vec![LeftOut {
                generation: 0,
                file_id: seg,
                positions: 1,
            }],
            ..Publish::default()
        })
    };
    let h = closed(History {
        records: vec![
            Record::new(1, 0, T0, Body::Sealed(vec![segs[0].clone()])),
            Record::new(2, 0, T0, Body::Sealed(vec![segs[1].clone()])),
            Record::new(3, 0, T0, gap_publish(&holders[0], 1)),
            Record::new(4, 0, T0, gap_publish(&holders[1], 2)),
        ],
        files: segs
            .iter()
            .chain(&holders)
            .map(|d| local(d, Place::Hot))
            .collect(),
        losses: vec![],
        mark_file_id: 3,
    });
    let (_, img) = image_with_corrupt(&h, &[1]);
    let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
    let at = |want: &dyn Fn(&Body) -> bool| p.records.iter().position(|r| want(&r.body)).unwrap();
    let seal =
        at(&|b| matches!(b, Body::Sealed(s) if s.iter().any(|d| d.file_ref() == seg_ref(2))));
    let first = at(&|b| matches!(b, Body::Publish(x) if x.published.first() == Some(&holders[0])));
    let second = at(&|b| matches!(b, Body::Publish(x) if x.published.first() == Some(&holders[1])));
    assert!(first < seal && seal < second, "{first} {seal} {second}");
    assert_eq!(p.catalogue.left_out_of(0, 2), Some(1));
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

fn moved(d: &FileDescription, residence: u8) -> Body {
    Residence {
        segments: vec![d.clone()],
        residence,
    }
    .to_body()
}

fn carried(epoch: u64, old: u64, body: Body) -> Record {
    let mut r = Record::new(epoch, 0, T0, body);
    r.old_epoch = Some(old);
    r
}

fn in_order(bodies: Vec<Body>) -> Vec<Record> {
    bodies
        .into_iter()
        .zip(1u64..)
        .map(|(b, e)| Record::new(e, 0, T0 + e as i64, b))
        .collect()
}

/// Q-10160: the move's preconditions are the writer's; the fold of the records around a corrupt one applies it.
#[test]
fn a_move_behind_a_corrupt_listing_or_cold_copy_is_planned_as_found() {
    let (s1, s2) = (segment(1, 1, 9), segment(2, 10, 19));
    let records = in_order(vec![
        Body::Sealed(vec![s1.clone()]),
        Body::Sealed(vec![s2.clone()]),
        cold_copy(&s2),
        moved(&s2, RESIDES_COLD),
        Body::Empty,
    ]);
    for place in [Place::Cold, Place::Hot] {
        let h = History {
            records: records.clone(),
            files: vec![local(&s1, Place::Hot), local(&s2, place)],
            losses: vec![],
            mark_file_id: 3,
        };
        for corrupt in [1, 2] {
            let (_, img) = image_with_corrupt(&h, &[corrupt]);
            let p = plan(&input(&img, &h), &FakeVerifier::default())
                .unwrap_or_else(|e| panic!("corrupt {corrupt}, found on {place:?}: {e:?}"));
            let e = p.catalogue.file(seg_ref(2)).unwrap();
            assert_eq!((e.is_live(), e.tier), (true, Tier::Cold));
        }
    }
}

#[test]
fn a_return_whose_move_is_corrupt_is_planned_on_hot() {
    let (s1, s2) = (segment(1, 1, 9), segment(2, 10, 19));
    let h = History {
        records: in_order(vec![
            Body::Sealed(vec![s1.clone(), s2.clone()]),
            cold_copy(&s2),
            moved(&s2, RESIDES_COLD),
            moved(&s2, RESIDES_HOT),
            Body::Empty,
        ]),
        files: vec![local(&s1, Place::Hot), local(&s2, Place::Hot)],
        losses: vec![],
        mark_file_id: 3,
    };
    let (_, img) = image_with_corrupt(&h, &[2]);
    assert!(Catalogue::replay(img.records()).is_ok());
    let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
    assert_eq!(p.catalogue.file(seg_ref(2)).unwrap().tier, Tier::Hot);
}

/// Q-10162: a lost residence record is restated from where the scan finds the file.
#[test]
fn a_file_found_only_on_cold_whose_move_is_corrupt_is_restated_on_cold() {
    let (s1, s2) = (segment(1, 1, 9), segment(2, 10, 19));
    let h = History {
        records: in_order(vec![
            Body::Sealed(vec![s1.clone()]),
            Body::Sealed(vec![s2.clone()]),
            cold_copy(&s2),
            moved(&s2, RESIDES_COLD),
            Body::Empty,
        ]),
        files: vec![local(&s1, Place::Hot), local(&s2, Place::Cold)],
        losses: vec![],
        mark_file_id: 3,
    };
    let (_, img) = image_with_corrupt(&h, &[3]);
    let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
    assert_eq!(p.catalogue.file(seg_ref(2)).unwrap().tier, Tier::Cold);
    assert_eq!(p.catalogue.file(seg_ref(1)).unwrap().tier, Tier::Hot);
    let restated: Vec<_> = p
        .records
        .iter()
        .filter(|r| r.old_epoch.is_none())
        .filter_map(|r| Residence::from_body(&r.body))
        .collect();
    assert_eq!(restated.len(), 1);
    let v = restated[0].as_ref().unwrap();
    assert_eq!((v.residence, v.segments.clone()), (RESIDES_COLD, vec![s2]));
    let (_, img) = image_with_corrupt(&h, &[4]);
    let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
    assert!(
        p.records
            .iter()
            .all(|r| r.old_epoch.is_some() || Residence::from_body(&r.body).is_none()),
        "a file the valid records already put on cold is not restated"
    );
}

/// Q-10161: residence is the highest identity epoch's, whatever order a rebuilt manifest folds the records in.
#[test]
fn a_carried_move_folded_before_its_listing_places_the_file() {
    let s2 = segment(2, 10, 19);
    let c = Catalogue::replay(&[
        carried(10, 3, moved(&s2, RESIDES_COLD)),
        Record::new(11, 0, T0, Body::Sealed(vec![s2])),
    ])
    .unwrap();
    assert_eq!(c.file(seg_ref(2)).unwrap().tier, Tier::Cold);
}

#[test]
fn a_carried_move_older_than_a_return_folded_before_it_leaves_the_file_returned() {
    let s2 = segment(2, 10, 19);
    let c = Catalogue::replay(&[
        Record::new(20, 0, T0, Body::Rebuild(Default::default())),
        carried(21, 1, Body::Sealed(vec![s2.clone()])),
        carried(22, 2, cold_copy(&s2)),
        carried(23, 9, moved(&s2, RESIDES_HOT)),
        Record::new(24, 0, T0, Body::Empty),
        carried(25, 5, moved(&s2, RESIDES_COLD)),
    ])
    .unwrap();
    assert_eq!(c.file(seg_ref(2)).unwrap().tier, Tier::Hot);
}

#[test]
fn a_carried_tier_gone_folded_after_a_later_copy_and_move_spares_them() {
    let s2 = segment(2, 10, 19);
    let c = Catalogue::replay(&[
        Record::new(20, 0, T0, Body::Rebuild(Default::default())),
        carried(21, 1, Body::Sealed(vec![s2.clone()])),
        Record::new(22, 0, T0, cold_copy(&s2)),
        Record::new(23, 0, T0, moved(&s2, RESIDES_COLD)),
        carried(24, 8, gone_through(7)),
    ])
    .unwrap();
    let e = c.file(seg_ref(2)).unwrap();
    assert_eq!(
        (e.tier, e.verified.contains(&Tier::Cold)),
        (Tier::Cold, true)
    );
    assert!(c.quarantined().is_empty());
}

#[test]
fn a_carried_move_folded_after_a_tier_gone_covering_it_is_a_finding_of_that_record() {
    let s2 = segment(2, 10, 19);
    let c = Catalogue::replay(&[
        Record::new(20, 0, T0, Body::Rebuild(Default::default())),
        carried(21, 1, Body::Sealed(vec![s2.clone()])),
        carried(22, 8, gone_through(7)),
        carried(23, 5, moved(&s2, RESIDES_COLD)),
    ])
    .unwrap();
    assert_eq!(c.quarantined().get(&seg_ref(2)), Some(&8));
}

#[test]
fn a_tier_gone_covers_a_move_at_its_field_3_folded_after_it_also_of_an_unlisted_file() {
    let (s2, s3) = (segment(2, 10, 19), segment(3, 20, 29));
    let c = Catalogue::replay(&[
        Record::new(20, 0, T0, Body::Rebuild(Default::default())),
        carried(21, 1, Body::Sealed(vec![s2.clone()])),
        carried(22, 8, gone_through(7)),
        carried(23, 7, moved(&s2, RESIDES_COLD)),
        carried(24, 6, moved(&s3, RESIDES_COLD)),
    ])
    .unwrap();
    assert_eq!(c.quarantined().get(&seg_ref(2)), Some(&8));
    assert_eq!(c.quarantined().get(&seg_ref(3)), Some(&8));
}

fn gone_through(through: u64) -> Body {
    TierGone {
        tier: Tier::Cold,
        store_id: STORE_ID,
        through,
    }
    .to_body()
}
