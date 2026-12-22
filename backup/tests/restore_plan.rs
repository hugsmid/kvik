//! The restore plan (`spec.md` §8 Restore step 1): scenarios for each rule and error, Q-108's record selection, and
//! properties over generated histories. Copies are copy-verified records (`0x27`, `format.md` A.14), so a carried
//! one gives the copy without the verified mark (Q-280).

use std::collections::BTreeSet;

use kvik_backup::plan::{PlanError, PlanInput, PlanMode, RestorePlan, plan, records_to_read};
use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::record::{AckedLoss, Acknowledgement, Body, Rebuild, Record};
use kvik_files::restore::{RestoreRecord, RestoredFile};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::manifest::{LossCause, LostRange, RecordPosition};
use kvik_log::mark::ResetStamp;
use kvik_log::setaside::RestoredEnd;
use proptest::prelude::*;

fn seg(generation: u32, file_id: u64, first: u64, last: u64) -> FileDescription {
    FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        generation,
        file_id,
        range: Some(((generation, first), (generation, last))),
        hash: [file_id as u8; 32],
        inputs: Vec::new(),
    }
}

fn seg_ref(file_id: u64) -> FileRef {
    FileRef {
        kind: kind::LOG_SEGMENT,
        file_id,
    }
}

fn copy_of(file_id: u64) -> DeepCopy {
    DeepCopy {
        size: 1000 + file_id,
        sha256: [(file_id as u8).wrapping_add(1); 32],
        restatement: 0,
    }
}

fn lost(first: RecordPosition, last: RecordPosition) -> LostRange {
    LostRange {
        positions: None,
        identity: first,
        first,
        last,
        file_id: 0,
        offset: 0,
        length: 0,
        cause: LossCause::TruncatedTail,
        boot_id: [2; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    }
}

/// Records of one generation; epochs are given in order by [`History::records`].
#[derive(Clone, Debug, Default)]
struct History {
    generation: u32,
    bodies: Vec<(Body, Option<u64>)>,
}

impl History {
    fn new(generation: u32) -> Self {
        Self {
            generation,
            bodies: Vec::new(),
        }
    }
    fn push(&mut self, b: Body) -> &mut Self {
        self.bodies.push((b, None));
        self
    }
    fn seal(&mut self, d: FileDescription) -> &mut Self {
        self.push(Body::Sealed(vec![d]))
    }
    fn copy(&mut self, file_id: u64) -> &mut Self {
        let d = self
            .bodies
            .iter()
            .rev()
            .find_map(|(b, _)| match b {
                Body::Sealed(ds) => ds.iter().find(|d| d.file_id == file_id).cloned(),
                _ => None,
            })
            .expect("a copy follows its seal");
        self.push(copy_body(&d))
    }
    fn lose(&mut self, first: RecordPosition, last: RecordPosition) -> &mut Self {
        self.push(Body::LostRange(lost(first, last)))
    }
    fn records(&self) -> Vec<Record> {
        self.bodies
            .iter()
            .enumerate()
            .map(|(i, (b, old))| Record {
                old_epoch: *old,
                ..Record::new(i as u64 + 1, self.generation, 0, b.clone())
            })
            .collect()
    }
}

fn copy_body(d: &FileDescription) -> Body {
    CopyVerified {
        file: d.clone(),
        tier: Tier::Deep,
        copy: copy_of(d.file_id),
    }
    .to_body()
}

fn catalogue(records: &[Record]) -> Catalogue {
    let mut c = Catalogue::new();
    for r in records {
        c.apply(r).unwrap();
    }
    c
}

fn input<'a>(c: &'a Catalogue, after: &'a [RecordPosition]) -> PlanInput<'a> {
    PlanInput {
        generation: c.generation() + 1,
        nonce: 77,
        source_generation: c.generation(),
        source: c,
        mode: PlanMode::Full,
        recovery_after: after,
        reported: NONE_REPORTED,
    }
}

static NONE_REPORTED: &std::collections::BTreeMap<
    kvik_files::desc::FileRef,
    kvik_files::tier::DeepCopy,
> = &std::collections::BTreeMap::new();

fn plan_of(h: &History) -> RestorePlan {
    plan(&input(&catalogue(&h.records()), &[])).unwrap()
}

fn listed(p: &RestorePlan) -> Vec<u64> {
    p.record
        .files
        .iter()
        .map(|f| f.description.file_id)
        .collect()
}

fn gen0() -> History {
    let mut h = History::new(0);
    h.seal(seg(0, 1, 1, 10))
        .copy(1)
        .seal(seg(0, 2, 11, 20))
        .copy(2);
    h
}

#[test]
fn the_restored_end_is_the_last_copied_position_and_the_record_lists_each_copy() {
    let p = plan_of(&gen0());
    assert_eq!(p.record.restored_end, (0, 20));
    assert_eq!(p.record.generation, 1);
    assert_eq!(
        p.record.stamp,
        ResetStamp {
            sequence: 1,
            nonce: 77
        }
    );
    assert_eq!(listed(&p), vec![1, 2]);
    assert_eq!(p.record.files[1].copy, copy_of(2));
    assert_eq!(p.record.files[1].tier, Tier::Hot);
    assert_eq!(p.fetch, p.record.files);
    assert!(p.record.carried_ends.is_empty());
    assert!(!p.record.drill);
}

#[test]
fn a_listed_segment_with_no_copy_ends_the_restored_log_and_is_not_named() {
    let mut h = gen0();
    h.seal(seg(0, 3, 21, 30)).seal(seg(0, 4, 31, 40)).copy(4);
    let p = plan_of(&h);
    assert_eq!(p.record.restored_end, (0, 20));
    assert_eq!(listed(&p), vec![1, 2, 4]);
    // The copied segment past the end is set aside, listed and fetched.
    assert!(p.record.set_aside().holds((0, 31)));
    assert_eq!(p.fetch.last().unwrap().description.file_id, 4);
}

#[test]
fn a_gap_a_recorded_loss_covers_does_not_end_the_restored_log_a_partly_covered_one_does() {
    let mut h = gen0();
    h.lose((0, 21), (0, 24)).seal(seg(0, 3, 25, 30)).copy(3);
    assert_eq!(plan_of(&h).record.restored_end, (0, 30));
    let mut h = gen0();
    h.lose((0, 21), (0, 23)).seal(seg(0, 3, 25, 30)).copy(3);
    assert_eq!(plan_of(&h).record.restored_end, (0, 20));
    let mut h = gen0();
    h.lose((0, 22), (0, 24)).seal(seg(0, 3, 25, 30)).copy(3);
    assert_eq!(plan_of(&h).record.restored_end, (0, 20));
}

#[test]
fn a_tail_loss_leaves_the_restored_end_at_the_last_held_position() {
    let mut h = gen0();
    h.lose((0, 21), (0, 24));
    assert_eq!(plan_of(&h).record.restored_end, (0, 20));
}

#[test]
fn a_gap_followed_by_a_recovery_entry_naming_the_position_before_it_does_not_end_the_restored_log()
{
    let mut h = gen0();
    h.seal(seg(0, 3, 25, 30)).copy(3);
    let c = catalogue(&h.records());
    let end = |after: &[RecordPosition]| plan(&input(&c, after)).unwrap().record.restored_end;
    assert_eq!(end(&[]), (0, 20));
    assert_eq!(end(&[(0, 20)]), (0, 30));
    assert_eq!(end(&[(0, 19)]), (0, 20));
    assert_eq!(end(&[(1, 20)]), (0, 20));
    // A loss over the start of the gap: the entry names the loss's end as `after`.
    let mut h = gen0();
    h.lose((0, 21), (0, 22)).seal(seg(0, 3, 25, 30)).copy(3);
    let c = catalogue(&h.records());
    assert_eq!(
        plan(&input(&c, &[(0, 22)])).unwrap().record.restored_end,
        (0, 30)
    );
    // A loss after an uncovered part: no entry follows that part directly.
    let mut h = gen0();
    h.lose((0, 23), (0, 24)).seal(seg(0, 3, 25, 30)).copy(3);
    let c = catalogue(&h.records());
    assert_eq!(
        plan(&input(&c, &[(0, 20)])).unwrap().record.restored_end,
        (0, 20)
    );
}

#[test]
fn a_recovery_entry_in_a_segment_with_no_copy_bridges_nothing() {
    let mut h = gen0();
    h.seal(seg(0, 3, 25, 30)).seal(seg(0, 4, 31, 40)).copy(4);
    let c = catalogue(&h.records());
    let p = plan(&input(&c, &[(0, 20)])).unwrap();
    assert_eq!(p.record.restored_end, (0, 20));
}

#[test]
fn a_recorded_copy_is_restored_from_after_a_rebuild_clears_its_verified_mark() {
    let mut h = gen0();
    h.push(Body::Rebuild(Rebuild::default()));
    let c = catalogue(&h.records());
    assert!(!c.file(seg_ref(1)).unwrap().verified.contains(&Tier::Deep));
    let p = plan(&input(&c, &[])).unwrap();
    assert_eq!(p.record.restored_end, (0, 20));
    assert_eq!(listed(&p), vec![1, 2]);
}

#[test]
fn a_store_whose_first_position_is_not_copied_restores_to_the_origin() {
    let mut h = History::new(0);
    h.seal(seg(0, 1, 1, 10)).seal(seg(0, 2, 11, 20)).copy(2);
    let p = plan_of(&h);
    assert_eq!(p.record.restored_end, (0, 0));
    assert_eq!(listed(&p), vec![2]);
}

fn read_record(end: RecordPosition, files: &[(FileDescription, u64)]) -> RestoreRecord {
    RestoreRecord {
        file_losses: Vec::new(),
        file_loss_acks: Vec::new(),
        generation: 1,
        stamp: ResetStamp {
            sequence: 1,
            nonce: 5,
        },
        source_generation: 0,
        restored_end: end,
        carried_ends: Vec::new(),
        losses: vec![lost((0, 3), (0, 3))],
        acknowledgements: vec![AckedLoss {
            identity: (0, 3),
            first: (0, 3),
            last: (0, 3),
        }],
        entry_losses: vec![lost((0, 30), (0, 30))],
        files: files
            .iter()
            .map(|(d, id)| RestoredFile {
                description: d.clone(),
                tier: Tier::Hot,
                copy: copy_of(*id),
            })
            .collect(),
        drill: false,
    }
}

/// Generation 1, restored to `0:20` from segments 1 and 2 with segment 3 (`0:21` to `0:30`) set aside.
fn gen1() -> History {
    let mut h = History::new(1);
    h.push(
        read_record(
            (0, 20),
            &[
                (seg(0, 1, 1, 10), 1),
                (seg(0, 2, 11, 20), 2),
                (seg(0, 3, 21, 30), 3),
            ],
        )
        .to_body(),
    );
    h
}

#[test]
fn a_generation_with_no_position_restores_to_the_end_of_the_record_it_read() {
    let p = plan_of(&gen1());
    assert_eq!(p.record.generation, 2);
    assert_eq!(p.record.source_generation, 1);
    assert_eq!(p.record.restored_end, (0, 20));
    assert_eq!(
        p.record.carried_ends,
        vec![RestoredEnd {
            generation: 1,
            end: (0, 20)
        }]
    );
    assert_eq!(listed(&p), vec![1, 2, 3]);
}

#[test]
fn the_source_generation_is_scanned_from_sequence_1_and_carries_the_ends_losses_and_acknowledgements()
 {
    let mut h = gen1();
    h.seal(seg(1, 4, 1, 8))
        .copy(4)
        .seal(seg(1, 5, 9, 12))
        .lose((1, 13), (1, 13))
        .push(Body::Acknowledgement(Acknowledgement {
            seen: Vec::new(),
            outcome: None,
            restored: None,
            losses: vec![AckedLoss {
                identity: (1, 13),
                first: (1, 13),
                last: (1, 13),
            }],
            rebuild: None,
            restated: None,
        }));
    let p = plan_of(&h);
    assert_eq!(p.record.restored_end, (1, 8));
    assert_eq!(listed(&p), vec![1, 2, 3, 4]);
    let s = p.record.set_aside();
    assert!(s.holds((0, 21)) && s.holds((1, 9)) && !s.holds((1, 8)) && !s.holds((0, 20)));
    let identities: Vec<_> = p.record.losses.iter().map(|l| l.identity).collect();
    assert_eq!(identities, vec![(0, 3), (1, 13)]);
    assert_eq!(p.record.acknowledgements.len(), 2);
    assert_eq!(p.record.entry_losses, vec![lost((0, 30), (0, 30))]);
}

#[test]
fn a_restore_of_a_restore_carries_the_read_records_own_end_then_its_carried_ones() {
    let mut first = gen1();
    first.seal(seg(1, 4, 1, 8)).copy(4);
    let p1 = plan_of(&first);
    let mut second = History::new(2);
    second.push(p1.record.to_body());
    let p2 = plan_of(&second);
    assert_eq!(p2.record.restored_end, (1, 8));
    assert_eq!(
        p2.record.carried_ends,
        vec![
            RestoredEnd {
                generation: 2,
                end: (1, 8)
            },
            RestoredEnd {
                generation: 1,
                end: (0, 20)
            }
        ]
    );
    assert_eq!(listed(&p2), listed(&p1));
}

#[test]
fn a_file_missing_at_or_below_a_carried_end_fails_the_plan() {
    let mut h = History::new(1);
    h.push(read_record((0, 20), &[(seg(0, 1, 1, 10), 1)]).to_body());
    let c = catalogue(&h.records());
    assert_eq!(
        plan(&input(&c, &[])),
        Err(PlanError::MissingBelowEnd { at: (0, 11) })
    );
    h.seal(seg(0, 2, 11, 20));
    let c = catalogue(&h.records());
    assert_eq!(
        plan(&input(&c, &[])),
        Err(PlanError::NotCopied { file: seg_ref(2) })
    );
    // A recorded loss there is no missing file.
    let mut h = History::new(1);
    h.push(read_record((0, 20), &[(seg(0, 1, 1, 10), 1)]).to_body())
        .lose((0, 11), (0, 20));
    assert_eq!(plan_of(&h).record.restored_end, (0, 20));
}

#[test]
fn the_plan_refuses_what_it_cannot_plan() {
    let empty = Catalogue::new();
    assert_eq!(plan(&input(&empty, &[])), Err(PlanError::NoRecords));
    let c = catalogue(&gen0().records());
    let at = |f: fn(&mut PlanInput<'_>)| {
        let mut i = input(&c, &[]);
        f(&mut i);
        plan(&i)
    };
    assert!(matches!(
        at(|i| i.generation = 0),
        Err(PlanError::Invalid(_))
    ));
    assert!(matches!(at(|i| i.nonce = 0), Err(PlanError::Invalid(_))));
    assert!(matches!(
        at(|i| i.source_generation = 1),
        Err(PlanError::Invalid(_))
    ));
    assert!(matches!(
        at(|i| i.source_generation = u32::MAX),
        Err(PlanError::GenerationsExhausted)
    ));
    let mut h = History::new(1);
    h.seal(seg(1, 1, 1, 5)).copy(1);
    assert!(matches!(
        plan(&input(&catalogue(&h.records()), &[])),
        Err(PlanError::Invalid(_))
    ));
}

#[test]
fn a_drill_marks_its_record_and_plans_what_a_restore_would() {
    let c = catalogue(&gen0().records());
    let full = plan(&input(&c, &[])).unwrap();
    let drill = plan(&PlanInput {
        mode: PlanMode::Drill,
        ..input(&c, &[])
    })
    .unwrap();
    assert!(drill.record.drill);
    assert_eq!(
        RestoreRecord {
            drill: false,
            ..drill.record
        },
        full.record
    );
}

#[test]
fn a_compacted_file_on_hot_is_neither_listed_nor_fetched_and_never_fills_a_gap() {
    let mut h = History::new(0);
    let comp = FileDescription {
        kind: kind::COMPACTED,
        class: FileClass::Current,
        generation: 0,
        file_id: 1,
        range: Some(((0, 1), (0, 20))),
        hash: [8; 32],
        inputs: vec![seg_ref(1)],
    };
    h.seal(seg(0, 1, 1, 10))
        .copy(1)
        .push(Body::Publish(kvik_files::record::Publish {
            left_out: Vec::new(),
            layouts: Vec::new(),
            published: vec![comp.clone()],
            retired: Vec::new(),
        }))
        .push(copy_body(&comp));
    let c = catalogue(&h.records());
    let p = plan(&input(&c, &[])).unwrap();
    assert_eq!(p.record.restored_end, (0, 10));
    let kinds = |fs: &[RestoredFile]| fs.iter().map(|f| f.description.kind).collect::<Vec<_>>();
    assert_eq!(kinds(&p.record.files), vec![kind::LOG_SEGMENT]);
    assert_eq!(kinds(&p.fetch), vec![kind::LOG_SEGMENT]);
}

#[test]
fn a_compacted_file_an_earlier_restore_listed_is_not_listed_again() {
    let comp = FileDescription {
        kind: kind::COMPACTED,
        class: FileClass::Revision,
        generation: 0,
        file_id: 1,
        range: Some(((0, 1), (0, 20))),
        hash: [8; 32],
        inputs: vec![seg_ref(1)],
    };
    let mut rr = read_record((0, 20), &[(seg(0, 1, 1, 10), 1), (seg(0, 2, 11, 20), 2)]);
    rr.files.insert(
        0,
        RestoredFile {
            description: comp.clone(),
            tier: Tier::Deep,
            copy: copy_of(9),
        },
    );
    rr.files.sort_by_key(|f| {
        (
            f.description.kind,
            f.description.generation,
            f.description.file_id,
        )
    });
    let mut h = History::new(1);
    h.push(rr.to_body());
    let p = plan_of(&h);
    assert!(
        p.record
            .files
            .iter()
            .all(|f| f.description.kind == kind::LOG_SEGMENT)
    );
    assert_eq!(
        p.fetch
            .iter()
            .map(|f| f.description.file_id)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(
        p.fetch
            .iter()
            .all(|f| f.description.kind == kind::LOG_SEGMENT)
    );
}

// ---- Q-108: which records a restore reads ----

/// Old records, then a rebuilt manifest that carries them, cut after `upload` of its records.
fn rebuilt(old: &History, upload: usize) -> Vec<Record> {
    let mut h = old.clone();
    let olds = old.records();
    h.push(Body::Rebuild(Rebuild::default()));
    for r in &olds {
        h.bodies.push((r.body.clone(), Some(r.epoch)));
    }
    h.push(Body::Empty);
    let all = h.records();
    all[..olds.len() + upload].to_vec()
}

#[test]
fn q108_a_rebuilt_manifest_only_partly_uploaded_is_not_read() {
    let mut old = gen0();
    old.seal(seg(0, 3, 21, 30)).copy(3);
    let n = old.records().len();
    for upload in 0..=n + 1 {
        let records = rebuilt(&old, upload);
        let read = records_to_read(&records);
        assert_eq!(read, &records[..n], "upload {upload}");
        assert_eq!(
            plan(&input(&catalogue(read), &[]))
                .unwrap()
                .record
                .restored_end,
            (0, 30)
        );
    }
    // Whole, it is read, its carried copies restorable (Q-295).
    let whole = rebuilt(&old, n + 2);
    let read = records_to_read(&whole);
    assert_eq!(read, &whole[n..]);
    assert_eq!(
        plan(&input(&catalogue(read), &[]))
            .unwrap()
            .record
            .restored_end,
        (0, 30)
    );
    // Reading from the rebuild record as soon as it is uploaded would read a truncated list of files.
    let partial = rebuilt(&old, 3);
    assert_eq!(catalogue(&partial[n..]).files().count(), 1);
    assert_eq!(catalogue(records_to_read(&partial)).files().count(), 3);
}

#[test]
fn q108_records_after_a_whole_rebuilt_manifest_are_read_with_it_and_a_later_partial_one_is_not() {
    let old = gen0();
    let n = old.records().len();
    let mut records = rebuilt(&old, n + 2);
    let mut later = History::new(0);
    later.bodies = records
        .iter()
        .map(|r| (r.body.clone(), r.old_epoch))
        .collect();
    later.seal(seg(0, 3, 21, 30)).copy(3);
    records = later.records();
    let read = records_to_read(&records);
    assert_eq!(read, &records[n..]);
    assert_eq!(
        plan(&input(&catalogue(read), &[]))
            .unwrap()
            .record
            .restored_end,
        (0, 30)
    );
    // A second rebuild, its carried records partly uploaded.
    later.push(Body::Rebuild(Rebuild::default()));
    later
        .bodies
        .push((records[n].body.clone(), Some(records[n].epoch)));
    let records = later.records();
    let read = records_to_read(&records);
    assert_eq!(read.len(), records.len() - n - 2);
    assert_eq!(read[0], records[n]);
}

// ---- Properties ----

#[derive(Clone, Copy, Debug)]
enum Gap {
    None,
    Lost,
    Recovery,
    Plain,
}

#[derive(Clone, Debug)]
struct Gen {
    history: History,
    after: Vec<RecordPosition>,
    /// For each segment: id, first and last sequence, copied.
    segments: Vec<(u64, u64, u64, bool)>,
    losses: Vec<(u64, u64)>,
}

fn gap() -> impl Strategy<Value = Gap> {
    prop_oneof![
        6 => Just(Gap::None),
        1 => Just(Gap::Lost),
        1 => Just(Gap::Recovery),
        1 => Just(Gap::Plain),
    ]
}

/// A generation-0 history: segments with gaps between them, copies made late and in any order, and perhaps a whole
/// rebuilt manifest after some record.
fn history() -> impl Strategy<Value = Gen> {
    (
        proptest::collection::vec((gap(), 1u64..4, 1u64..6, prop::bool::weighted(0.8)), 1..10),
        proptest::collection::vec(any::<prop::sample::Index>(), 10),
        proptest::option::of(any::<prop::sample::Index>()),
    )
        .prop_map(|(segs, places, rebuild)| {
            let mut h = History::new(0);
            h.push(Body::Empty);
            let mut after = Vec::new();
            let mut segments = Vec::new();
            let mut losses = Vec::new();
            let mut next = 1u64;
            for (i, (g, gap_len, len, copied)) in segs.into_iter().enumerate() {
                let id = i as u64 + 1;
                if i > 0 || !matches!(g, Gap::Recovery) {
                    match g {
                        Gap::None => {}
                        Gap::Lost => {
                            h.lose((0, next), (0, next + gap_len - 1));
                            losses.push((next, next + gap_len - 1));
                            next += gap_len;
                        }
                        Gap::Recovery => {
                            after.push((0, next - 1));
                            next += gap_len;
                        }
                        Gap::Plain => next += gap_len,
                    }
                }
                h.seal(seg(0, id, next, next + len - 1));
                segments.push((id, next, next + len - 1, copied));
                next += len;
            }
            for (k, (id, _, _, copied)) in segments.iter().enumerate() {
                if *copied {
                    let seal_at = h
                        .bodies
                        .iter()
                        .position(|(b, _)| matches!(b, Body::Sealed(d) if d[0].file_id == *id))
                        .unwrap();
                    let Body::Sealed(d) = &h.bodies[seal_at].0 else {
                        unreachable!()
                    };
                    let body = copy_body(&d[0]);
                    let span = h.bodies.len() - seal_at;
                    let at = seal_at + 1 + places[k % places.len()].index(span);
                    h.bodies.insert(at, (body, None));
                }
            }
            if let Some(at) = rebuild {
                let cut = 1 + at.index(h.bodies.len());
                let carried: Vec<(Body, Option<u64>)> = h.bodies[..cut]
                    .iter()
                    .enumerate()
                    .map(|(i, (b, _))| (b.clone(), Some(i as u64 + 1)))
                    .collect();
                let mut bodies = h.bodies[..cut].to_vec();
                bodies.push((Body::Rebuild(Rebuild::default()), None));
                bodies.extend(carried);
                bodies.push((Body::Empty, None));
                bodies.extend(h.bodies[cut..].iter().cloned());
                h.bodies = bodies;
            }
            Gen {
                history: h,
                after,
                segments,
                losses,
            }
        })
}

/// The restored end of `spec.md` §8 Restore step 1, walked one position at a time.
fn walked_end(g: &Gen) -> RecordPosition {
    let listed = |q: u64| g.segments.iter().any(|s| s.1 <= q && q <= s.2);
    let held = |q: u64| g.segments.iter().any(|s| s.3 && s.1 <= q && q <= s.2);
    let lost = |q: u64| g.losses.iter().any(|l| l.0 <= q && q <= l.1);
    let top = g.segments.iter().map(|s| s.2).max().unwrap_or(0);
    let mut end = 0;
    let mut q = 1;
    while q <= top {
        if held(q) {
            end = q;
        } else if !lost(q) {
            let Some(next) = (q..=top).find(|x| listed(*x)) else {
                break;
            };
            let bridged =
                held(next) && (q..next).all(|x| !lost(x)) && g.after.contains(&(0, q - 1));
            if !bridged {
                break;
            }
            q = next;
            continue;
        }
        q += 1;
    }
    (0, end)
}

proptest! {
    #[test]
    fn the_restored_end_is_the_one_the_spec_walks_to(g in history()) {
        let records = g.history.records();
        let c = catalogue(records_to_read(&records));
        let p = plan(&input(&c, &g.after)).unwrap();
        prop_assert_eq!(p.record.restored_end, walked_end(&g));
    }

    #[test]
    fn the_plan_names_every_copied_file_and_never_one_without_a_copy(g in history()) {
        let records = g.history.records();
        let c = catalogue(records_to_read(&records));
        let p = plan(&input(&c, &g.after)).unwrap();
        for f in &p.record.files {
            prop_assert_eq!(c.file(f.description.file_ref()).unwrap().deep.as_ref(), Some(&f.copy));
        }
        let named: BTreeSet<FileRef> = p.record.files.iter().map(|f| f.description.file_ref()).collect();
        let copied: BTreeSet<FileRef> =
            c.live().filter(|e| e.deep.is_some()).map(|e| e.description.file_ref()).collect();
        prop_assert_eq!(&named, &copied);
        prop_assert!(p.fetch.iter().all(|f| named.contains(&f.description.file_ref())));
        prop_assert_eq!(RestoreRecord::from_body(&p.record.to_body()), Some(Ok(p.record.clone())));
    }

    #[test]
    fn the_plan_is_deterministic_and_independent_of_the_order_copies_arrive_in(g in history()) {
        let records = g.history.records();
        let read = records_to_read(&records);
        let a = plan(&input(&catalogue(read), &g.after));
        prop_assert_eq!(&a, &plan(&input(&catalogue(read), &g.after)));
        let (copies, rest): (Vec<Record>, Vec<Record>) = read
            .iter()
            .cloned()
            .partition(|r| matches!(r.body, Body::Other { .. }));
        let mut moved: Vec<Record> = rest.into_iter().chain(copies.into_iter().rev()).collect();
        for (i, r) in moved.iter_mut().enumerate() {
            r.epoch = i as u64 + 1;
        }
        prop_assert_eq!(a, plan(&input(&catalogue(&moved), &g.after)));
    }

    #[test]
    fn the_plan_is_monotone_in_the_records_uploaded(g in history(), cut in any::<prop::sample::Index>()) {
        let records = g.history.records();
        let k = cut.index(records.len()) + 1;
        let full = catalogue(records_to_read(&records));
        let part = catalogue(records_to_read(&records[..k]));
        let a = plan(&input(&part, &g.after)).unwrap();
        let b = plan(&input(&full, &g.after)).unwrap();
        prop_assert!(a.record.restored_end <= b.record.restored_end);
        let named = |p: &RestorePlan| -> BTreeSet<FileRef> {
            p.record.files.iter().map(|f| f.description.file_ref()).collect()
        };
        prop_assert!(named(&a).is_subset(&named(&b)));
    }
}

fn file_loss(identity: RecordPosition, last: RecordPosition, file_id: u64) -> LostRange {
    LostRange {
        positions: Some(last.1 - identity.1 + 1),
        file_id,
        length: 4096,
        cause: LossCause::Corruption,
        ..lost(identity, last)
    }
}

/// Generation 0 with compacted file 7 over segment 1, copied, then lost file-scoped under (0, 3); and loss (0, 12)
/// with a log-scoped part, acknowledged, and a file-scoped part on compacted file 8.
fn with_file_losses() -> History {
    let comp =
        |file_id: u64, range: (RecordPosition, RecordPosition), input: u64| FileDescription {
            kind: kind::COMPACTED,
            class: FileClass::Current,
            generation: 0,
            file_id,
            range: Some(range),
            hash: [file_id as u8; 32],
            inputs: vec![seg_ref(input)],
        };
    let (c7, c8) = (
        comp(7, ((0, 1), (0, 10)), 1),
        comp(8, ((0, 11), (0, 20)), 2),
    );
    let mut h = gen0();
    h.push(Body::Publish(kvik_files::record::Publish {
        left_out: Vec::new(),
        layouts: Vec::new(),
        published: vec![c7.clone(), c8.clone()],
        retired: Vec::new(),
    }))
    .push(copy_body(&c7))
    .push(copy_body(&c8))
    .push(Body::LostRange(file_loss((0, 3), (0, 6), 7)))
    .lose((0, 12), (0, 13))
    .push(Body::LostRange(file_loss((0, 12), (0, 15), 8)))
    .push(Body::Acknowledgement(Acknowledgement {
        seen: Vec::new(),
        outcome: None,
        restored: None,
        losses: vec![AckedLoss {
            identity: (0, 12),
            first: (0, 12),
            last: (0, 13),
        }],
        rebuild: None,
        restated: None,
    }));
    h
}

/// What I-6 compares of a loss: identity, log-scoped range, each file with its range and count, acknowledged.
type LossView = (
    RecordPosition,
    Option<(RecordPosition, RecordPosition)>,
    BTreeSet<(FileRef, RecordPosition, RecordPosition, u64)>,
    bool,
);

fn loss_views(c: &Catalogue) -> Vec<LossView> {
    c.losses()
        .map(|l| {
            (
                l.identity(),
                l.log.as_ref().map(|r| (r.first, r.last)),
                l.files
                    .iter()
                    .map(|f| (f.file, f.record.first, f.record.last, f.positions))
                    .collect(),
                l.acknowledged,
            )
        })
        .collect()
}

/// The restored generation's catalogue: the plan's record as manifest block bytes, read back and folded.
fn restored(p: &RestorePlan) -> Catalogue {
    let r = Record::new(1, p.record.generation, 0, p.record.to_body());
    let b = r.encode().unwrap();
    let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    let read = Record::decode(b[0], false, &b[16..16 + len]).unwrap();
    catalogue(&[read])
}

#[test]
fn i6_a_source_with_file_scoped_losses_restores_them_with_identity_range_file_and_acknowledgement()
{
    let c = catalogue(&with_file_losses().records());
    let p = plan(&input(&c, &[])).unwrap();
    assert_eq!(
        p.record
            .file_losses
            .iter()
            .map(|l| (l.identity, l.file_id))
            .collect::<Vec<_>>(),
        vec![((0, 3), 7), ((0, 12), 8)]
    );
    let after = restored(&p);
    assert_eq!(loss_views(&after), loss_views(&c));
    assert_eq!(
        loss_views(&c).iter().map(|v| v.3).collect::<Vec<_>>(),
        vec![false, false]
    );
}

#[test]
fn a_lost_compacted_file_is_neither_listed_nor_fetched() {
    let p = plan(&input(&catalogue(&with_file_losses().records()), &[])).unwrap();
    assert_eq!(listed(&p), vec![1, 2]);
    assert!(
        p.fetch
            .iter()
            .all(|f| f.description.kind == kind::LOG_SEGMENT)
    );
}

#[test]
fn a_carried_file_loss_folds_without_its_file() {
    let p = plan(&input(&catalogue(&with_file_losses().records()), &[])).unwrap();
    let after = restored(&p);
    for f in [7, 8] {
        let file = FileRef {
            kind: kind::COMPACTED,
            file_id: f,
        };
        assert!(after.file(file).is_none());
        assert!(after.is_lost_file(file));
    }
    assert_eq!(after.lost_file_positions(0), 4 + 4);
}

#[test]
fn the_restore_record_carries_a_log_scoped_loss_as_recorded() {
    let mut h = gen0();
    h.lose((0, 21), (0, 30));
    assert_eq!(plan_of(&h).record.losses, vec![lost((0, 21), (0, 30))]);
}

/// The source's acknowledgement of a file-scoped loss (its findings seen) is carried in `0x25` field 15 (Q-8963).
#[test]
fn a_loss_whose_file_finding_was_seen_restores_acknowledged_q_8963() {
    let mut h = with_file_losses();
    let seen = catalogue(&h.records())
        .losses()
        .find(|l| l.identity() == (0, 12))
        .unwrap()
        .files
        .iter()
        .map(|f| f.finding)
        .collect::<Vec<_>>();
    h.push(Body::Acknowledgement(Acknowledgement {
        seen,
        outcome: None,
        restored: None,
        losses: Vec::new(),
        rebuild: None,
        restated: None,
    }));
    let c = catalogue(&h.records());
    let p = plan(&input(&c, &[])).unwrap();
    assert_eq!(p.record.file_loss_acks, vec![((0, 12), 8)]);
    let source = loss_views(&c);
    assert_eq!(
        source.iter().map(|v| v.3).collect::<Vec<_>>(),
        vec![false, true]
    );
    assert_eq!(loss_views(&restored(&p)), source);
}

/// Every (identity, file) pair is planned once: two files under one identity, and one file under two identities.
#[test]
fn the_plan_carries_each_file_of_each_file_scoped_loss_once() {
    let mut h = with_file_losses();
    h.push(Body::LostRange(file_loss((0, 3), (0, 6), 8)))
        .push(Body::LostRange(file_loss((0, 3), (0, 6), 7)));
    let c = catalogue(&h.records());
    let seen = c
        .losses()
        .find(|l| l.identity() == (0, 3))
        .unwrap()
        .files
        .iter()
        .map(|f| f.finding)
        .collect::<Vec<_>>();
    h.push(Body::Acknowledgement(Acknowledgement {
        seen,
        outcome: None,
        restored: None,
        losses: Vec::new(),
        rebuild: None,
        restated: None,
    }));
    let c = catalogue(&h.records());
    let p = plan(&input(&c, &[])).unwrap();
    assert_eq!(
        p.record
            .file_losses
            .iter()
            .map(|l| (l.identity, l.file_id))
            .collect::<Vec<_>>(),
        vec![((0, 3), 7), ((0, 3), 8), ((0, 12), 8)]
    );
    assert_eq!(
        p.record.file_loss_acks,
        vec![((0, 3), 7), ((0, 3), 8), ((0, 12), 8)]
    );
    assert_eq!(loss_views(&restored(&p)), loss_views(&c));
}

#[test]
fn a_restore_does_not_carry_a_void_restored_closing_that_would_close_an_open_loss() {
    let mut h = gen0();
    let mut again = lost((0, 13), (0, 13));
    again.identity = (0, 12);
    again.extends = true;
    h.lose((0, 12), (0, 14))
        .push(Body::Acknowledgement(Acknowledgement {
            restated: None,
            seen: Vec::new(),
            outcome: Some(1),
            restored: Some(3),
            losses: vec![AckedLoss {
                identity: (0, 12),
                first: (0, 12),
                last: (0, 14),
            }],
            rebuild: None,
        }))
        .push(Body::LostRange(again));
    let src = catalogue(&h.records());
    assert!(!src.loss((0, 12)).unwrap().acknowledged);
    let p = plan(&input(&src, &[])).unwrap();
    assert!(p.record.acknowledgements.is_empty());
    let mut dst = Catalogue::new();
    dst.apply(&Record::new(1, 1, 0, p.record.to_body()))
        .unwrap();
    assert!(!dst.loss((0, 12)).unwrap().acknowledged);
}

/// Q-11550: a restored generation's compacted ids start above every compacted file a carried loss names.
#[test]
fn a_restored_catalogue_floors_compacted_ids_above_each_carried_lost_file() {
    let c = catalogue(&with_file_losses().records());
    let p = plan(&input(&c, &[])).unwrap();
    let r = catalogue(&[Record {
        epoch: 1,
        generation: p.record.generation,
        written_at: 0,
        old_epoch: None,
        body: p.record.to_body(),
        ignorable: Vec::new(),
    }]);
    let lost = r
        .lost_files()
        .map(|l| l.file)
        .filter(|f| f.kind == kind::COMPACTED)
        .map(|f| f.file_id)
        .max()
        .expect("the restore record carries a lost compacted file");
    assert!(r.id_floor(kind::COMPACTED) >= lost, "{lost}");
}

/// A file listed again after its loss (Q-12876) is no loss in the restored store, which would withhold its rows, and
/// its closing record goes with it, as it would close a later loss of that identity (Q-12878).
#[test]
fn a_restore_carries_no_file_loss_for_a_file_that_is_back() {
    let mut h = with_file_losses();
    let c7 = catalogue(&h.records())
        .file(FileRef {
            kind: kind::COMPACTED,
            file_id: 7,
        })
        .unwrap()
        .description
        .clone();
    let publish = |published: &[&FileDescription], retired: &[&FileDescription]| {
        Body::Publish(kvik_files::record::Publish {
            published: published.iter().map(|d| (*d).clone()).collect(),
            retired: retired.iter().map(|d| (*d).clone()).collect(),
            ..Default::default()
        })
    };
    h.push(publish(&[], &[&c7]));
    let files = |h: &History| {
        let p = plan_of(h);
        let ids: Vec<u64> = p.record.file_losses.iter().map(|l| l.file_id).collect();
        (ids, p.record.acknowledgements.len())
    };
    assert_eq!(files(&h), (vec![7, 8], 1));
    h.push(publish(&[&c7], &[]))
        .push(Body::Acknowledgement(Acknowledgement {
            outcome: Some(1),
            restored: Some(4),
            losses: vec![AckedLoss {
                identity: (0, 3),
                first: (0, 3),
                last: (0, 6),
            }],
            ..Default::default()
        }));
    assert!(catalogue(&h.records()).loss((0, 3)).unwrap().acknowledged);
    assert_eq!(files(&h), (vec![8], 1), "the operator's entry alone");
    let dst = restored(&plan_of(&h));
    assert!(dst.loss((0, 3)).is_none());
    assert!(dst.acknowledged_ranges().all(|(id, ..)| id == (0, 12)));
}

/// Under a file listed again no loss says why the copied log has a gap, so the restored log ends before it.
#[test]
fn a_loss_whose_file_is_back_covers_no_gap_in_the_copied_log() {
    let d = FileDescription {
        kind: kind::COMPACTED,
        class: FileClass::Current,
        ..seg(0, 7, 11, 20)
    };
    let publish = |published: Vec<FileDescription>, retired: Vec<FileDescription>| {
        Body::Publish(kvik_files::record::Publish {
            published,
            retired,
            ..Default::default()
        })
    };
    let mut h = History::new(0);
    h.seal(seg(0, 1, 1, 10))
        .copy(1)
        .push(publish(vec![d.clone()], Vec::new()))
        .seal(seg(0, 3, 21, 30))
        .copy(3)
        .push(Body::LostRange(file_loss((0, 11), (0, 20), 7)))
        .push(publish(Vec::new(), vec![d.clone()]));
    assert_eq!(plan_of(&h).record.restored_end, (0, 30));
    h.push(publish(vec![d], Vec::new()));
    let p = plan_of(&h);
    assert_eq!(p.record.restored_end, (0, 10));
    assert!(p.record.file_losses.is_empty());
}
