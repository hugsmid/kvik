//! Generated seals, publishes and other records, valid and broken, over whatever catalogue they meet.

use std::collections::BTreeMap;

use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::layout::CompactedLayout;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{
    AckedLoss, Acknowledgement, Body, OUTCOME_REBUILT_IN_PLACE, OUTCOME_RESTORED, Publish, Rebuild,
    Record, Restated,
};
use kvik_files::residence::{RELEASED_NO_COPY, RESIDES_COLD, Residence};
use kvik_files::restore::{RestoreRecord, RestoredFile};
use kvik_files::tier::{CopyVerified, DeepCopy, TierGone};
use kvik_log::manifest::{LossCause, LostRange};
use kvik_log::mark::ResetStamp;
use proptest::prelude::*;

use super::support::*;
use super::{covered, scan_segments};

pub type Out = (FileDescription, CompactedLayout);

pub fn publish(mut out: Vec<Out>, mut retired: Vec<FileDescription>) -> Body {
    out.sort_by_key(|o| o.0.file_ref());
    retired.sort_by_key(FileDescription::file_ref);
    Body::Publish(Publish {
        left_out: Vec::new(),
        published: out.iter().map(|o| o.0.clone()).collect(),
        layouts: out.into_iter().map(|o| o.1).collect(),
        retired,
    })
}

pub fn laid(d: &FileDescription, run_id: u64, run_count: u32) -> CompactedLayout {
    CompactedLayout {
        run_id,
        run_count,
        ..layout_of(d)
    }
}

/// A run's one output over positions of generation 0.
pub fn output(id: u64, first: u64, last: u64, inputs: &[FileRef]) -> Out {
    let d = compacted(id, FileClass::Current, (first, last), inputs);
    let l = laid(&d, id, 1);
    (d, l)
}

/// One output holding what `ins` hold, which it retires.
pub fn merge_of(id: u64, ins: &[Out]) -> Body {
    let facts = ins.iter().map(|x| x.1.fact_count).sum();
    let refs: Vec<_> = ins.iter().map(|x| x.0.file_ref()).collect();
    let (lo, hi) = (ins[0].0.range.unwrap().0.1, ins.last().unwrap());
    let (d, mut l) = output(id, lo, hi.0.range.unwrap().1.1, &refs);
    l.level = 1;
    l.fact_count = facts;
    l.positions = vec![(0, facts)];
    publish(vec![(d, l)], ins.iter().map(|x| x.0.clone()).collect())
}

/// Another file in place of `x`.
pub fn replacement_of(id: u64, x: &Out) -> Out {
    let (mut d, mut l) = x.clone();
    d.file_id = id;
    d.hash = hash_of(d.file_ref());
    l.file_id = id;
    (d, l)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Break {
    SkippedSegment,
    SecondRun,
    RowDropped,
    WrongCount,
    CountsDiffer,
    Unlaid,
    UnlistedInput,
    OutsideSpan,
    MixedInputs,
}

#[derive(Clone, Debug)]
pub enum Op {
    /// Past every listed position.
    Seal(u64),
    /// From an offset into a listed segment: inside it, over its end, or from its start.
    SealNear(usize, u64, u64),
    SealAcrossGenerations,
    SealWithoutRange,
    /// Uncovered segments of one generation, or of each, and whether the output is two files.
    Run(usize, bool, bool, Option<Break>),
    /// A record listing a segment and publishing a run over it and every one uncovered.
    SealedRun(u64),
    Merge(usize, usize, bool, Option<Break>),
    Replace(usize, usize, Option<Break>),
    ReplaceOtherwise(usize, u8),
    RetireListed(usize),
    RetireUnlisted(bool),
    /// A listed compacted file published again, with a layout.
    Republish(usize),
    Restate(usize, bool),
    Copy(usize, bool),
    Reside(usize, bool),
    LoseRange(usize),
    LoseFile(usize),
    /// An uncovered segment, whole.
    LoseSegment(usize),
    /// Closes the loss of an uncovered segment as restored in full.
    RestoreSegment(usize),
    Withdraw(usize),
    Quarantine(usize),
    TierGone,
    Rebuild(u64),
    Acknowledge,
    Empty,
}

pub fn seal_run_merge() -> BoxedStrategy<Op> {
    prop_oneof![
        6 => (1u64..6).prop_map(Op::Seal),
        5 => (1usize..4, any::<bool>(), any::<bool>()).prop_map(|(n, two, all)| Op::Run(n, two, all, None)),
        1 => (1u64..6).prop_map(Op::SealedRun),
        3 => (any::<usize>(), 1usize..4, any::<bool>()).prop_map(|(i, n, two)| Op::Merge(i, n, two, None)),
        2 => (any::<usize>(), 1usize..3).prop_map(|(i, n)| Op::Replace(i, n, None)),
    ]
    .boxed()
}

pub fn beside_the_rule() -> BoxedStrategy<Op> {
    let i = any::<usize>();
    prop_oneof![
        (i, any::<bool>()).prop_map(|(i, b)| Op::Copy(i, b)),
        (i, any::<bool>()).prop_map(|(i, b)| Op::Reside(i, b)),
        i.prop_map(Op::LoseRange),
        i.prop_map(Op::LoseFile),
        i.prop_map(Op::Quarantine),
        Just(Op::TierGone),
        (0u64..60).prop_map(Op::Rebuild),
        Just(Op::Acknowledge),
        Just(Op::Empty),
    ]
    .boxed()
}

pub fn unusual() -> BoxedStrategy<Op> {
    let i = any::<usize>();
    prop_oneof![
        4 => (i, 0u64..3, 1u64..7).prop_map(|(i, a, n)| Op::SealNear(i, a, n)),
        1 => Just(Op::SealAcrossGenerations),
        1 => Just(Op::SealWithoutRange),
        1 => i.prop_map(Op::RetireListed),
        1 => any::<bool>().prop_map(Op::RetireUnlisted),
        1 => i.prop_map(Op::Republish),
        3 => i.prop_map(Op::LoseSegment),
        1 => i.prop_map(Op::RestoreSegment),
        2 => i.prop_map(Op::Withdraw),
        2 => (i, any::<bool>()).prop_map(|(i, b)| Op::Restate(i, b)),
    ]
    .boxed()
}

pub fn broken() -> BoxedStrategy<Op> {
    use Break::*;
    let run = prop::sample::select(vec![
        SkippedSegment,
        SecondRun,
        WrongCount,
        CountsDiffer,
        Unlaid,
        UnlistedInput,
        OutsideSpan,
        MixedInputs,
    ]);
    let merge = prop::sample::select(vec![
        RowDropped,
        WrongCount,
        CountsDiffer,
        Unlaid,
        UnlistedInput,
    ]);
    let i = any::<usize>();
    prop_oneof![
        4 => (1usize..4, any::<bool>(), run).prop_map(|(n, two, b)| Op::Run(n, two, false, Some(b))),
        3 => (i, 1usize..4, any::<bool>(), merge).prop_map(|(i, n, two, b)| Op::Merge(i, n, two, Some(b))),
        1 => (i, 1usize..3, prop::sample::select(vec![RowDropped, WrongCount, Unlaid]))
            .prop_map(|(i, n, b)| Op::Replace(i, n, Some(b))),
        2 => (i, 0u8..4).prop_map(|(i, how)| Op::ReplaceOtherwise(i, how)),
    ]
    .boxed()
}

pub fn any_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        10 => seal_run_merge(),
        2 => beside_the_rule(),
        2 => unusual(),
        2 => broken(),
    ]
}

pub fn pick<T: Clone>(of: &[T], i: usize) -> Option<T> {
    of.get(i.checked_rem(of.len())?).cloned()
}

pub fn drop_a_row(l: &mut CompactedLayout) {
    l.fact_count = l.fact_count.saturating_sub(1);
}

/// Applies the break to a record's outputs, as far as the outputs alone show it.
pub fn break_outputs(out: &mut [Out], how: Option<Break>) {
    let last = out.last_mut().expect("an output");
    match how {
        Some(Break::RowDropped) => drop_a_row(&mut last.1),
        Some(Break::WrongCount) => out.iter_mut().for_each(|o| o.1.run_count += 1),
        Some(Break::CountsDiffer) => last.1.run_count += 1,
        Some(Break::OutsideSpan) => last.0.range.as_mut().unwrap().1.1 += 1,
        Some(Break::UnlistedInput) => last.0.inputs.push(match last.0.inputs[0].kind {
            kind::LOG_SEGMENT => seg_ref(1 << 40),
            _ => comp_ref(1 << 40),
        }),
        _ => {}
    }
}

pub fn unlay(b: Body) -> Body {
    match b {
        Body::Publish(p) => Body::Publish(Publish {
            layouts: Vec::new(),
            ..p
        }),
        b => b,
    }
}

/// What the ops see of a catalogue, and the ids and positions the next record takes.
pub struct World<'a> {
    pub c: &'a Catalogue,
    pub generation: u32,
    pub run_id: u64,
}

impl World<'_> {
    fn next_id(&self, k: u8) -> u64 {
        // An unlisted input's id is far above the rest.
        let ids = self.c.files().map(|e| e.description.file_ref());
        ids.filter(|f| f.kind == k)
            .map(|f| f.file_id)
            .max()
            .unwrap_or(0)
            + 1
    }

    fn seg(&self, id: u64, first: u64, last: u64) -> FileDescription {
        let g = self.generation;
        FileDescription {
            generation: g,
            range: Some(((g, first), (g, last))),
            ..segment(id, first, last)
        }
    }

    fn next_sequence(&self) -> u64 {
        let ends = self.c.files().filter_map(|e| e.description.range);
        let ends = ends.filter(|r| r.1.0 == self.generation).map(|r| r.1.1);
        ends.max().unwrap_or(0) + 1
    }

    fn live(&self, k: u8) -> Vec<FileDescription> {
        let live = self.c.live().map(|e| e.description.clone());
        live.filter(|d| d.kind == k).collect()
    }

    fn live_outputs(&self) -> Vec<Out> {
        let live = self.live(kind::COMPACTED).into_iter();
        let mut out: Vec<Out> = live
            .filter_map(|d| self.c.layout(d.file_ref()).cloned().map(|l| (d, l)))
            .collect();
        out.sort_by_key(|o| (o.0.range, o.0.file_id));
        out
    }

    /// The first `n` uncovered segments of the first generation with any, or of each.
    fn uncovered(&self, n: usize, of_each: bool) -> Vec<FileDescription> {
        let gens = scan_segments(self.c).into_values();
        let open = gens.map(|s| s.into_iter().filter(|s| !s.1).take(n).collect::<Vec<_>>());
        open.filter(|s| !s.is_empty())
            .take(if of_each { usize::MAX } else { 1 })
            .flatten()
            .map(|s| self.c.file(s.0.2).unwrap().description.clone())
            .collect()
    }

    /// A run over `inputs`, in one file or, where they hold two positions of one generation, two.
    fn run(&self, inputs: &[FileDescription], two: bool) -> Vec<Out> {
        let lo = inputs.iter().map(|d| d.range.unwrap().0).min().unwrap();
        let hi = inputs.iter().map(|d| d.range.unwrap().1).max().unwrap();
        let ranges = if two && lo.0 == hi.0 && lo < hi {
            vec![(lo, lo), ((lo.0, lo.1 + 1), hi)]
        } else {
            vec![(lo, hi)]
        };
        let refs: Vec<_> = inputs.iter().map(FileDescription::file_ref).collect();
        (self.next_id(kind::COMPACTED)..)
            .zip(&ranges)
            .map(|(id, r)| {
                let mut d = compacted(id, FileClass::Current, (1, 1), &refs);
                d.generation = self.generation;
                d.range = Some(*r);
                let l = laid(&d, self.run_id, ranges.len() as u32);
                (d, l)
            })
            .collect()
    }

    fn merge(&self, ins: &[Out], two: bool) -> Vec<Out> {
        let descriptions: Vec<_> = ins.iter().map(|x| x.0.clone()).collect();
        let mut counts: BTreeMap<u32, u64> = BTreeMap::new();
        for (g, n) in ins.iter().flat_map(|x| &x.1.positions) {
            *counts.entry(*g).or_default() += n;
        }
        let facts = ins.iter().map(|x| x.1.fact_count).sum::<u64>();
        let two = two && facts > 1 && counts.values().next().is_some_and(|n| *n > 1);
        let mut out = self.run(&descriptions, two);
        for o in &mut out {
            o.1.level = 1;
            o.1.fact_count = facts;
            o.1.positions = counts.iter().map(|(g, n)| (*g, *n)).collect();
        }
        if let [a, b] = &mut out[..] {
            a.1.fact_count = 1;
            a.1.positions.truncate(1);
            a.1.positions[0].1 = 1;
            b.1.fact_count -= 1;
            b.1.positions[0].1 -= 1;
        }
        out
    }

    /// The record body of `op`; `None` where the catalogue has nothing for it.
    pub fn body(&self, op: &Op) -> Option<Body> {
        let seg_id = self.next_id(kind::LOG_SEGMENT);
        let at = self.next_sequence();
        let any_file = |i| pick(&[self.live(1), self.live(2)].concat(), i);
        Some(match *op {
            Op::Seal(n) => Body::Sealed(vec![self.seg(seg_id, at, at + n - 1)]),
            Op::SealNear(i, offset, n) => {
                let listed: Vec<_> = scan_segments(self.c)
                    .remove(&self.generation)?
                    .into_iter()
                    .collect();
                let first = pick(&listed, i)?.0.0 + offset;
                Body::Sealed(vec![self.seg(seg_id, first, first + n - 1)])
            }
            Op::SealAcrossGenerations => {
                let mut d = self.seg(seg_id, at, at);
                d.range.as_mut()?.1 = (self.generation + 1, 3);
                Body::Sealed(vec![d])
            }
            Op::SealWithoutRange => {
                let mut d = self.seg(seg_id, at, at);
                d.range = None;
                Body::Sealed(vec![d])
            }
            Op::Run(n, two, of_each, how) => {
                let mut inputs = self.uncovered(n + 1, of_each);
                match how {
                    Some(Break::SkippedSegment) if inputs.len() > 1 => drop(inputs.remove(0)),
                    Some(Break::SecondRun) => {
                        let taken = covered(self.c).into_iter().next()?;
                        inputs.push(self.c.file(taken)?.description.clone());
                    }
                    _ => {}
                }
                if inputs.is_empty() {
                    return None;
                }
                let mut out = self.run(&inputs, two);
                if how == Some(Break::MixedInputs) {
                    let other = self.live_outputs().first()?.0.file_ref();
                    out[0].0.inputs.push(other);
                }
                break_outputs(&mut out, how);
                let b = publish(out, Vec::new());
                if how == Some(Break::Unlaid) {
                    unlay(b)
                } else {
                    b
                }
            }
            Op::SealedRun(n) => {
                let new = self.seg(seg_id, at, at + n - 1);
                let mut inputs = self.uncovered(usize::MAX, false);
                inputs.retain(|d| d.generation == self.generation);
                inputs.push(new.clone());
                let Body::Publish(mut p) = publish(self.run(&inputs, false), Vec::new()) else {
                    unreachable!()
                };
                p.published.insert(0, new);
                Body::Publish(p)
            }
            Op::Merge(i, n, two, how) => {
                let live = self.live_outputs();
                let i = i.checked_rem(live.len())?;
                let ins: Vec<_> = live.into_iter().skip(i).take(n).collect();
                let mut out = self.merge(&ins, two);
                break_outputs(&mut out, how);
                let b = publish(out, ins.into_iter().map(|x| x.0).collect());
                if how == Some(Break::Unlaid) {
                    unlay(b)
                } else {
                    b
                }
            }
            Op::Replace(i, n, how) => {
                let live = self.live_outputs();
                let i = i.checked_rem(live.len())?;
                let mut ins: Vec<_> = live.into_iter().skip(i).take(n).collect();
                if how.is_none() {
                    // Each is paired with the first output of its run: two files of one run take two records.
                    ins.dedup_by_key(|x| x.1.run_id);
                }
                let mut out: Vec<_> = (self.next_id(kind::COMPACTED)..)
                    .zip(&ins)
                    .map(|(id, x)| replacement_of(id, x))
                    .collect();
                break_outputs(&mut out, how);
                let b = publish(out, ins.into_iter().map(|x| x.0).collect());
                if how == Some(Break::Unlaid) {
                    unlay(b)
                } else {
                    b
                }
            }
            Op::ReplaceOtherwise(i, how) => {
                let x = pick(&self.live_outputs(), i)?;
                let mut y = replacement_of(self.next_id(kind::COMPACTED), &x);
                match how {
                    0 => y.0.class = FileClass::Revision,
                    1 => y.1.level += 1,
                    2 => y.1.run_id += 1000,
                    _ => {
                        let r = y.0.range.as_mut()?;
                        r.1 = r.0;
                    }
                }
                publish(vec![y], vec![x.0])
            }
            Op::RetireListed(i) => publish(Vec::new(), vec![any_file(i)?]),
            Op::RetireUnlisted(compacted_file) => {
                let d = if compacted_file {
                    let near = pick(&self.live(kind::LOG_SEGMENT), 0)?;
                    let mut d = compacted(1 << 20, FileClass::Current, (1, 1), &[near.file_ref()]);
                    d.file_id += self.next_id(kind::COMPACTED);
                    d
                } else {
                    self.seg(seg_id, at, at)
                };
                publish(Vec::new(), vec![d])
            }
            Op::Republish(i) => {
                let d = pick(&self.live(kind::COMPACTED), i)?;
                let l = self.c.layout(d.file_ref()).cloned();
                let l = l.unwrap_or_else(|| laid(&d, self.run_id, 1));
                publish(vec![(d, l)], Vec::new())
            }
            Op::Restate(i, from_the_front) => {
                let mut segs = self.live(kind::LOG_SEGMENT);
                segs.retain(|d| self.c.naming(d.file_ref()).next().is_none());
                segs.retain(|d| d.range.is_some_and(|(a, b)| a < b && a.0 == b.0));
                let mut d = pick(&segs, i)?;
                let r = d.range.as_mut()?;
                if from_the_front {
                    r.0.1 += 1;
                } else {
                    r.1.1 -= 1;
                }
                let restatement = self.c.file(d.file_ref())?.restatement + 1;
                Body::Acknowledgement(Acknowledgement {
                    outcome: Some(OUTCOME_REBUILT_IN_PLACE),
                    restated: Some(Restated {
                        restatement,
                        description: d,
                    }),
                    ..Default::default()
                })
            }
            Op::Copy(i, cold) => {
                let file = any_file(i)?;
                let restatement = self.c.file(file.file_ref())?.restatement;
                CopyVerified {
                    tier: if cold { Tier::Cold } else { Tier::Deep },
                    copy: DeepCopy {
                        size: 9,
                        sha256: file.hash,
                        restatement: if cold { 0 } else { restatement },
                    },
                    file,
                }
                .to_body()
            }
            Op::Reside(i, released) => Residence {
                segments: vec![if released {
                    pick(&self.live(kind::LOG_SEGMENT), i)?
                } else {
                    any_file(i)?
                }],
                residence: if released {
                    RELEASED_NO_COPY
                } else {
                    RESIDES_COLD
                },
            }
            .to_body(),
            Op::LoseRange(i) => Body::LostRange(LostRange {
                file_id: seg_id + i as u64 % 3,
                ..lost(at, at, at + 1, LossCause::Corruption, false)
            }),
            Op::LoseSegment(i) => {
                let d = pick(&self.uncovered(usize::MAX, true), i)?;
                let (first, last) = d.range?;
                Body::LostRange(LostRange {
                    file_id: d.file_id,
                    identity: first,
                    first,
                    last,
                    ..lost(0, 0, 0, LossCause::Corruption, false)
                })
            }
            Op::RestoreSegment(i) => {
                let (first, last) = pick(&self.uncovered(usize::MAX, true), i)?.range?;
                Body::Acknowledgement(Acknowledgement {
                    losses: vec![AckedLoss {
                        identity: first,
                        first,
                        last,
                    }],
                    outcome: Some(OUTCOME_RESTORED),
                    restored: Some(last.1 - first.1 + 1),
                    ..Default::default()
                })
            }
            Op::Withdraw(i) => withdraw(pick(&self.uncovered(usize::MAX, true), i)?),
            Op::LoseFile(i) => {
                let d = pick(&self.live(kind::COMPACTED), i)?;
                let ((_, first), (_, last)) = d.range?;
                Body::LostRange(LostRange {
                    positions: Some(1),
                    file_id: d.file_id,
                    ..lost(first, first, last.max(first), LossCause::Corruption, false)
                })
            }
            Op::Quarantine(i) => Quarantine {
                file: any_file(i)?,
                reason: Reason::DamagedOnHot,
                copy_tried: CopyTried::None,
            }
            .to_body(),
            Op::TierGone => TierGone {
                tier: Tier::Cold,
                store_id: STORE_ID,
                through: self.c.last_epoch(),
            }
            .to_body(),
            Op::Rebuild(floor) => Body::Rebuild(Rebuild {
                presumed_epoch: 0,
                last_valid_before: 0,
                files_found: 0,
                losses_restated: 0,
                floors: vec![(kind::LOG_SEGMENT, floor), (kind::COMPACTED, 2 * floor)],
                identities_rebuilt: 0,
                gaps: Vec::new(),
            }),
            Op::Acknowledge => Body::Acknowledgement(Acknowledgement::default()),
            Op::Empty => Body::Empty,
        })
    }
}

/// A generation's first record: three segments and a run's file over the first two.
pub fn restored() -> Record {
    let segs = [segment(1, 1, 4), segment(2, 5, 9), segment(3, 10, 11)];
    let mut over = compacted(1, FileClass::Current, (1, 9), &[seg_ref(1), seg_ref(2)]);
    over.generation = 0;
    let files = segs.into_iter().chain([over]);
    let rr = RestoreRecord {
        file_losses: Vec::new(),
        file_loss_acks: Vec::new(),
        log_loss_acks: Vec::new(),
        generation: 1,
        stamp: ResetStamp {
            sequence: 1,
            nonce: 7,
        },
        source_generation: 0,
        restored_end: (0, 11),
        carried_ends: Vec::new(),
        losses: Vec::new(),
        acknowledgements: Vec::new(),
        entry_losses: Vec::new(),
        files: files
            .map(|description| RestoredFile {
                description,
                tier: Tier::Hot,
                copy: DeepCopy {
                    size: 50,
                    sha256: [6; 32],
                    restatement: 0,
                },
            })
            .collect(),
        drill: false,
    };
    Record::new(1, 1, T0, rr.to_body())
}

/// One op, whether its record is a carried one, and whether a record that ends the rule's hold stays.
pub fn steps(op: impl Strategy<Value = Op>) -> impl Strategy<Value = Vec<(Op, bool, bool)>> {
    let step = (op, prop::bool::weighted(0.2), prop::bool::weighted(0.15));
    prop::collection::vec(step, 1..40)
}
