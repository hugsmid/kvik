use std::collections::{BTreeMap, VecDeque};

use kvik_files::desc::FileClass;
use kvik_files::quarantine::{CopyTried, Reason};
use kvik_files::record::{Acknowledgement, OUTCOME_REBUILT_IN_PLACE, Publish, Rebuild, Restated};
use kvik_files::residence::{RELEASED_DEEP, RESIDES_COLD};
use kvik_files::restore::RestoredFile;
use kvik_files::tier::{DeepCopy, TierGone};
use kvik_log::mark::ResetStamp;
use proptest::prelude::*;

use super::super::driver::take;
use super::super::reference;
use super::*;
use crate::marker::Summary;

const G: u32 = 1;

fn record(epoch: u64, old_epoch: Option<u64>, body: Body) -> Record {
    Record {
        epoch,
        generation: G,
        written_at: 1,
        old_epoch,
        body,
        ignorable: Vec::new(),
    }
}

fn segment(file_id: u64, first: u64, last: u64) -> FileDescription {
    FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        generation: G,
        file_id,
        range: Some(((G, first), (G, last))),
        hash: [file_id as u8; 32],
        inputs: Vec::new(),
    }
}

fn compacted(file_id: u64, inputs: &[FileDescription]) -> FileDescription {
    let first = inputs.iter().filter_map(|d| d.range).map(|r| r.0).min();
    let last = inputs.iter().filter_map(|d| d.range).map(|r| r.1).max();
    FileDescription {
        kind: kind::COMPACTED,
        class: FileClass::Current,
        inputs: inputs.iter().map(FileDescription::file_ref).collect(),
        range: first.zip(last),
        ..segment(file_id, 0, 0)
    }
}

fn copy_of(d: &FileDescription, restatement: u32) -> CopyVerified {
    CopyVerified {
        file: d.clone(),
        tier: Tier::Deep,
        copy: DeepCopy {
            size: 1,
            sha256: [1; 32],
            restatement,
        },
    }
}

fn restated(d: &FileDescription, restatement: u32, first: u64) -> Body {
    let range = d.range.map(|(_, last)| ((G, first), last));
    Body::Acknowledgement(Acknowledgement {
        outcome: Some(OUTCOME_REBUILT_IN_PLACE),
        restated: Some(Restated {
            restatement,
            description: FileDescription { range, ..d.clone() },
        }),
        ..Acknowledgement::default()
    })
}

fn size(d: &FileDescription) -> Option<u64> {
    (!d.file_id.is_multiple_of(7)).then_some(d.file_id * 10 + u64::from(d.kind))
}

/// A manifest, the driver's cursor and its view of it, as `Uploader` moves them.
struct Rig {
    truth: Catalogue,
    /// The records the view has not seen.
    unseen: Vec<Record>,
    cursor: Cursor,
    view: View,
    next_id: u64,
}

impl Rig {
    fn new() -> Self {
        Self {
            truth: Catalogue::new(),
            unseen: Vec::new(),
            cursor: Cursor {
                uploaded: 0,
                scanned: 0,
                pending: VecDeque::new(),
                copied_at: BTreeMap::new(),
                summary: Summary::default(),
                marked: Summary::default(),
                next_marker: 1,
            },
            view: View::default(),
            next_id: 1,
        }
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id - 1
    }

    /// Writes `body`, or an empty record where the manifest would refuse it.
    fn write(&mut self, old_epoch: Option<u64>, body: Body) {
        let epoch = self.truth.last_epoch() + 1;
        let mut r = record(epoch, old_epoch, body);
        if self.truth.apply(&r).is_err() {
            r = record(epoch, None, Body::Empty);
            self.truth.apply(&r).unwrap();
        }
        self.unseen.push(r);
    }

    fn live(&self, k: u8) -> Vec<FileEntry> {
        let live = self.truth.live().filter(|e| e.description.kind == k);
        live.cloned().collect()
    }

    fn seal(&mut self, n: usize) {
        let ids: Vec<u64> = (0..n).map(|_| self.id()).collect();
        // Neighbours overlap, as set-aside duplicates do, so a restated one can pass the next.
        let segments = ids.iter().map(|i| segment(*i, i * 3, i * 3 + 9)).collect();
        self.write(None, Body::Sealed(segments));
    }

    fn publish(&mut self, inputs: &[FileDescription], retired: &[FileDescription]) {
        let published = vec![compacted(self.id(), inputs)];
        self.write(
            None,
            Body::Publish(Publish {
                published,
                retired: retired.to_vec(),
                ..Publish::default()
            }),
        );
    }

    /// The manifest rebuilt: the rebuild record, then the live files' listings and copies carried under new epochs.
    fn rebuild(&mut self) {
        let old = std::mem::take(&mut self.truth);
        self.unseen.clear();
        let mut e = old.last_epoch() + 1;
        let mut records = vec![record(e, None, Body::Rebuild(Rebuild::default()))];
        let mut carry = |body| {
            e += 1;
            records.push(record(e, Some(e - 1), body));
        };
        for f in old.live().filter(|e| e.restatement == 0) {
            let d = f.description.clone();
            carry(match d.kind {
                kind::LOG_SEGMENT => Body::Sealed(vec![d]),
                _ => Body::Publish(Publish {
                    published: vec![d],
                    ..Publish::default()
                }),
            });
            if f.deep.is_some() {
                carry(copy_of(&f.description, 0).to_body());
            }
        }
        for r in records {
            self.truth.apply(&r).unwrap();
            self.unseen.push(r);
        }
    }

    /// What `Uploader::refresh` does.
    fn refresh(&mut self) {
        let last = self.truth.last_epoch();
        if self.cursor.scanned >= last {
            return;
        }
        let records = std::mem::take(&mut self.unseen);
        if !self.view.apply(&records, last) {
            self.view.load(Arc::new(self.truth.clone()));
        }
        take(&mut self.cursor, records, self.view.catalogue());
        self.view.update(Some(&self.cursor));
    }

    /// The front record goes up, whether or not it is ready.
    fn upload(&mut self) {
        let Some(u) = self.cursor.pending.pop_front() else {
            return;
        };
        self.cursor.uploaded = u.record.epoch;
        self.view.touch(&u.record);
        self.view.update(Some(&self.cursor));
    }

    fn check(&mut self) {
        assert_eq!(self.view.catalogue(), &self.truth);
        let queue = reference::queue(&self.truth);
        let kept: Vec<FileRef> = self.view.queue.iter().map(|k| k.2).collect();
        let refs: Vec<FileRef> = queue.iter().map(|e| e.description.file_ref()).collect();
        assert_eq!(kept, refs);
        assert_eq!(self.view.first().as_ref(), queue.first().copied());
        let bytes = queue.iter().filter_map(|e| size(&e.description)).sum();
        assert_eq!(self.view.queued(size), (queue.len() as u64, bytes));
        if let Some(u) = self.cursor.pending.front() {
            assert_eq!(
                self.view.ready(&u.record),
                reference::ready(&u.record, &self.truth),
                "{u:?}"
            );
        }
        assert_eq!(
            self.view.backed_up_through(),
            reference::backed_up_through(&self.cursor, &self.truth)
        );
    }

    fn see(&mut self) {
        self.refresh();
        self.check();
    }
}

#[derive(Clone, Debug)]
enum Op {
    Seal(usize),
    Publish(prop::sample::Index),
    Merge(prop::sample::Index),
    Copy(prop::sample::Index),
    CopyFirst,
    CarriedCopy(prop::sample::Index),
    Restate(prop::sample::Index, u64),
    Restore(prop::sample::Index, bool),
    CarriedRebuild,
    Rebuild,
    TierGone,
    Residence(prop::sample::Index, u8),
    Quarantine(prop::sample::Index),
    Unknown,
    Empty,
    See,
    Upload(usize),
}

fn op() -> impl Strategy<Value = Op> {
    let at = any::<prop::sample::Index>;
    prop_oneof![
        5 => (0usize..4).prop_map(Op::Seal),
        2 => at().prop_map(Op::Publish),
        2 => at().prop_map(Op::Merge),
        3 => at().prop_map(Op::Copy),
        6 => Just(Op::CopyFirst),
        1 => at().prop_map(Op::CarriedCopy),
        3 => (at(), 0u64..9).prop_map(|(i, n)| Op::Restate(i, n)),
        1 => (at(), any::<bool>()).prop_map(|(i, c)| Op::Restore(i, c)),
        1 => Just(Op::CarriedRebuild),
        1 => Just(Op::Rebuild),
        1 => Just(Op::TierGone),
        1 => (at(), prop_oneof![Just(RESIDES_COLD), Just(RELEASED_DEEP)])
            .prop_map(|(i, r)| Op::Residence(i, r)),
        1 => at().prop_map(Op::Quarantine),
        1 => Just(Op::Unknown),
        1 => Just(Op::Empty),
        6 => Just(Op::See),
        6 => (1usize..5).prop_map(Op::Upload),
    ]
}

fn pick(from: &[FileEntry], i: prop::sample::Index) -> Option<FileEntry> {
    (!from.is_empty()).then(|| from[i.index(from.len())].clone())
}

fn play(m: &mut Rig, op: Op) {
    let files: Vec<FileEntry> = m.truth.files().cloned().collect();
    match op {
        Op::Seal(n) => m.seal(n),
        Op::Publish(i) => {
            if let Some(e) = pick(&m.live(kind::LOG_SEGMENT), i) {
                m.publish(&[e.description], &[]);
            }
        }
        Op::Merge(i) => {
            let live = m.live(kind::COMPACTED);
            if live.len() > 1 {
                let at = i.index(live.len() - 1);
                let two = [
                    live[at].description.clone(),
                    live[at + 1].description.clone(),
                ];
                m.publish(&two, &two);
            }
        }
        Op::Copy(i) => {
            if let Some(e) = pick(&files, i) {
                m.write(None, copy_of(&e.description, e.restatement).to_body());
            }
        }
        Op::CopyFirst => {
            let first = reference::queue(&m.truth).first().map(|e| (*e).clone());
            if let Some(e) = first {
                m.write(None, copy_of(&e.description, e.restatement).to_body());
            }
        }
        Op::CarriedCopy(i) => {
            if let Some(e) = pick(&files, i) {
                m.write(Some(1), copy_of(&e.description, e.restatement).to_body());
            }
        }
        Op::Restate(i, n) => {
            if let Some(e) = pick(&m.live(kind::LOG_SEGMENT), i) {
                let ((_, first), _) = e.description.range.unwrap();
                m.write(None, restated(&e.description, e.restatement + 1, first + n));
            }
        }
        Op::Restore(i, carried) => {
            let new = segment(m.id(), 0, 2);
            let mut listed = vec![(new, 0)];
            listed.extend(pick(&files, i).map(|e| (e.description, e.restatement)));
            listed.sort_by_key(|(d, _)| (d.kind, d.generation, d.file_id));
            let files = listed
                .into_iter()
                .map(|(description, restatement)| RestoredFile {
                    copy: copy_of(&description, restatement).copy,
                    description,
                    tier: Tier::Hot,
                });
            let rr = RestoreRecord {
                generation: G,
                stamp: ResetStamp {
                    sequence: 1,
                    nonce: 7,
                },
                source_generation: 0,
                restored_end: (0, 9),
                carried_ends: Vec::new(),
                losses: Vec::new(),
                acknowledgements: Vec::new(),
                entry_losses: Vec::new(),
                files: files.collect(),
                file_losses: Vec::new(),
                file_loss_acks: Vec::new(),
                drill: false,
            };
            m.write(carried.then_some(1), rr.to_body());
        }
        Op::CarriedRebuild => m.write(Some(1), Body::Rebuild(Rebuild::default())),
        Op::Rebuild => m.rebuild(),
        Op::TierGone => {
            let gone = TierGone {
                tier: Tier::Cold,
                store_id: [2; 16],
                through: m.truth.last_epoch(),
            };
            m.write(None, gone.to_body());
        }
        Op::Residence(i, residence) => {
            if let Some(e) = pick(&m.live(kind::LOG_SEGMENT), i) {
                let segments = vec![e.description];
                m.write(
                    None,
                    Residence {
                        segments,
                        residence,
                    }
                    .to_body(),
                );
            }
        }
        Op::Quarantine(i) => {
            if let Some(e) = pick(&files, i) {
                let q = Quarantine {
                    file: e.description,
                    reason: Reason::DamagedOnHot,
                    copy_tried: CopyTried::None,
                };
                m.write(None, q.to_body());
            }
        }
        Op::Unknown => m.write(
            None,
            Body::Other {
                record_type: 0x7e,
                skippable: true,
                fields: Vec::new(),
            },
        ),
        Op::Empty => m.write(None, Body::Empty),
        Op::See => m.see(),
        Op::Upload(n) => {
            m.see();
            for _ in 0..n {
                m.upload();
                m.check();
            }
        }
    }
}

proptest! {
    #[test]
    fn the_kept_view_equals_one_worked_out_from_the_whole_catalogue_after_any_records(
        ops in prop::collection::vec(op(), 0..60)
    ) {
        let mut m = Rig::new();
        for op in ops {
            play(&mut m, op);
        }
        m.see();
    }
}

fn queued(m: &Rig) -> Vec<u64> {
    m.view.queue.iter().map(|k| k.2.file_id).collect()
}

#[test]
fn a_restated_file_moves_in_the_queue_to_its_new_position() {
    let mut m = Rig::new();
    m.seal(2);
    m.see();
    assert_eq!(queued(&m), [1, 2]);
    let first = m.live(kind::LOG_SEGMENT)[0].description.clone();
    m.write(None, restated(&first, 1, 8));
    m.see();
    assert_eq!(queued(&m), [2, 1]);
}

#[test]
fn a_rebuild_record_puts_every_file_back_in_the_queue() {
    for carried in [false, true] {
        let mut m = Rig::new();
        m.seal(3);
        for e in m.live(kind::LOG_SEGMENT) {
            m.write(None, copy_of(&e.description, 0).to_body());
        }
        m.see();
        assert_eq!(queued(&m), []);
        if carried {
            m.write(Some(1), Body::Rebuild(Rebuild::default()));
        } else {
            m.rebuild();
        }
        m.see();
        assert_eq!(queued(&m), [1, 2, 3]);
    }
}

#[test]
fn records_that_change_no_upload_look_at_no_entry() {
    let mut m = Rig::new();
    m.seal(3);
    m.see();
    let d = m.live(kind::LOG_SEGMENT)[0].description.clone();
    let before = m.view.visited();
    m.write(None, Body::Empty);
    let segments = vec![d];
    let residence = RESIDES_COLD;
    m.write(
        None,
        Residence {
            segments,
            residence,
        }
        .to_body(),
    );
    m.refresh();
    assert_eq!(m.view.visited(), before);
}

#[test]
fn records_that_stop_short_of_the_last_synced_epoch_load_the_view_again() {
    let mut m = Rig::new();
    m.seal(1);
    m.see();
    m.seal(1);
    m.seal(1);
    let last = m.truth.last_epoch();
    assert!(!m.view.apply(&m.unseen[..1], last));
    assert!(m.view.apply(&m.unseen, last));
}

#[test]
fn a_file_whose_size_could_not_be_read_is_asked_again_until_it_is() {
    let mut m = Rig::new();
    m.seal(2);
    m.refresh();
    assert_eq!(m.view.queued(|d| (d.file_id == 1).then_some(5)), (2, 5));
    assert_eq!(m.view.queued(|_| None), (2, 5));
    assert_eq!(m.view.queued(|_| Some(7)), (2, 12));
    assert_eq!(m.view.queued(|_| panic!("both sizes are known")), (2, 12));
}
