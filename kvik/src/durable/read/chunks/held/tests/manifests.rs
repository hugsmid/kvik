//! Record bodies made for whatever catalogue they meet, valid and broken, all of generation 0.

use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::layout::CompactedLayout;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{
    Acknowledgement, Body, LeftOut, OUTCOME_FROM_COPY, OUTCOME_REBUILT_IN_PLACE, Publish, Restated,
};
use kvik_files::residence::{RELEASED_NO_COPY, RESIDES_COLD, Residence};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::manifest::{LossCause, LostRange};
use proptest::prelude::*;

pub(super) type Out = (FileDescription, CompactedLayout);

#[derive(Clone, Debug)]
pub(super) enum Op {
    Seal(u64),
    /// Over so many of the first uncovered segments; the flag leaves a position of each out.
    Run(usize, bool),
    /// Over the second uncovered segment: the rule fails until a run covers the first.
    RunSkipping,
    /// A record listing a segment and publishing a run over all that are uncovered.
    SealedRun,
    Merge(usize, usize),
    /// Of a file of two rows or more: no layout counts none.
    MergeDroppingARow(usize),
    Replace(usize),
    Retire(usize),
    RunUnlaid,
    UnlaidAhead,
    LoseRange,
    LoseFile(usize),
    LoseUnlisted,
    Restate(usize),
    Copy(usize),
    Reside(usize),
    Release(usize),
    Quarantine(usize),
    /// Lists a retired file a loss names again, with nothing else.
    Relist(usize),
    /// Clears a finding of a file from its copy.
    ClearFinding(usize),
    Empty,
    /// A record the catalogue refuses: every later read fails.
    Refused,
}

pub(super) fn op() -> impl Strategy<Value = Op> {
    let i = any::<usize>();
    prop_oneof![
        30 => (1u64..6).prop_map(Op::Seal),
        30 => (1usize..4, prop::bool::weighted(0.3)).prop_map(|(n, out)| Op::Run(n, out)),
        4 => Just(Op::RunSkipping),
        4 => Just(Op::SealedRun),
        12 => (i, 2usize..4).prop_map(|(i, n)| Op::Merge(i, n)),
        1 => i.prop_map(Op::MergeDroppingARow),
        6 => i.prop_map(Op::Replace),
        3 => i.prop_map(Op::Retire),
        1 => Just(Op::RunUnlaid),
        1 => Just(Op::UnlaidAhead),
        3 => Just(Op::LoseRange),
        4 => i.prop_map(Op::LoseFile),
        2 => Just(Op::LoseUnlisted),
        3 => i.prop_map(Op::Restate),
        3 => i.prop_map(Op::Copy),
        3 => i.prop_map(Op::Reside),
        3 => i.prop_map(Op::Release),
        3 => i.prop_map(Op::Quarantine),
        6 => i.prop_map(Op::Relist),
        3 => i.prop_map(Op::ClearFinding),
        3 => Just(Op::Empty),
        1 => Just(Op::Refused),
    ]
}

/// The body of `op`; `None` where the catalogue has nothing for it.
pub(super) fn body(c: &Catalogue, op: &Op) -> Option<Body> {
    let any_file = |i| pick(c.live().map(|e| e.description.clone()).collect(), i);
    let any_out = |i| pick(live_outputs(c), i);
    let open = uncovered(c);
    Some(match *op {
        Op::Seal(n) => seal(c, n),
        Op::Run(..) | Op::RunUnlaid if open.is_empty() => return None,
        Op::Run(n, false) => run(c, n),
        Op::Run(n, true) => {
            let mut p = published(run(c, n));
            p.left_out = open.iter().take(n).filter_map(left_out).collect();
            p.left_out.sort_by_key(|e| e.file_id);
            Body::Publish(p)
        }
        Op::RunSkipping => run_over(c, open.get(1..2)?),
        Op::SealedRun => {
            let new = sealed(c, 3);
            let all: Vec<_> = open.iter().chain([&new]).cloned().collect();
            let mut p = published(run_over(c, &all));
            p.published.insert(0, new);
            Body::Publish(p)
        }
        Op::Merge(i, n) => {
            let live = live_outputs(c);
            let i = i.checked_rem(live.len())?;
            merge(c, &live[i..live.len().min(i + n)])
        }
        Op::MergeDroppingARow(i) => {
            let old = any_out(i).filter(|x| x.1.fact_count > 1)?;
            let mut p = published(merge(c, &[old]));
            p.layouts[0].fact_count -= 1;
            Body::Publish(p)
        }
        Op::Replace(i) => {
            let old = any_out(i)?;
            let mut new = old.clone();
            new.0.file_id = next_id(c, kind::COMPACTED);
            new.1.file_id = new.0.file_id;
            publish(vec![new], vec![old.0])
        }
        Op::Retire(i) => retire(&any_out(i)?),
        Op::RunUnlaid => {
            let mut p = published(run(c, 1));
            p.layouts.clear();
            Body::Publish(p)
        }
        Op::UnlaidAhead => unlaid_ahead(c),
        Op::LoseRange => lost_range(c),
        Op::LoseFile(i) => lost_file(c, any_out(i)?.0.file_id),
        Op::LoseUnlisted => lost_unlisted(c, next_id(c, kind::COMPACTED)),
        Op::Restate(i) => {
            let mut free = open;
            free.retain(|d| c.file(d.file_ref()).is_some_and(|e| e.is_live()));
            free.retain(|d| d.range.is_some_and(|(a, b)| a < b));
            let mut d = pick(free, i)?;
            d.range.as_mut()?.1.1 -= 1;
            let restatement = c.file(d.file_ref())?.restatement + 1;
            Body::Acknowledgement(Acknowledgement {
                outcome: Some(OUTCOME_REBUILT_IN_PLACE),
                restated: Some(Restated {
                    restatement,
                    description: d,
                }),
                ..Default::default()
            })
        }
        Op::Copy(i) => {
            let file = any_file(i)?;
            CopyVerified {
                tier: Tier::Deep,
                copy: DeepCopy {
                    size: 9,
                    sha256: file.hash,
                    restatement: c.file(file.file_ref())?.restatement,
                },
                file,
            }
            .to_body()
        }
        Op::Reside(i) => Residence {
            segments: vec![any_file(i)?],
            residence: RESIDES_COLD,
        }
        .to_body(),
        Op::Release(i) => {
            let mut covered = segments(c);
            covered.retain(|d| c.naming(d.file_ref()).next().is_some());
            Residence {
                segments: vec![pick(covered, i)?],
                residence: RELEASED_NO_COPY,
            }
            .to_body()
        }
        Op::Quarantine(i) => Quarantine {
            file: any_file(i)?,
            reason: Reason::DamagedOnHot,
            copy_tried: CopyTried::None,
        }
        .to_body(),
        Op::Relist(i) => {
            let lost: Vec<_> = c.lost_files().map(|l| l.file).collect();
            let gone = c.files().filter(|e| !e.is_live());
            let gone = gone.map(|e| e.description.clone());
            let back = pick(gone.filter(|d| lost.contains(&d.file_ref())).collect(), i)?;
            Body::Publish(Publish {
                published: vec![back],
                ..Publish::default()
            })
        }
        Op::ClearFinding(i) => {
            let (file, epoch) = pick(c.quarantined().iter().collect(), i)?;
            Body::Acknowledgement(Acknowledgement {
                outcome: Some(OUTCOME_FROM_COPY),
                seen: vec![Corruption::File {
                    file: *file,
                    epoch: *epoch,
                }],
                ..Default::default()
            })
        }
        Op::Empty => Body::Empty,
        Op::Refused => {
            let gone = c.files().filter(|e| !e.is_live());
            let d = gone
                .map(|e| &e.description)
                .find(|d| d.kind == kind::COMPACTED && c.layout(d.file_ref()).is_some())?;
            publish(vec![file_of(c, d.file_id)], vec![])
        }
    })
}

fn pick<T: Clone>(of: Vec<T>, i: usize) -> Option<T> {
    of.get(i.checked_rem(of.len())?).cloned()
}

fn published(b: Body) -> Publish {
    match b {
        Body::Publish(p) => p,
        _ => unreachable!("a publish"),
    }
}

/// The next id past the listed files' alone, so that a file recorded lost unlisted may be listed later.
fn next_id(c: &Catalogue, k: u8) -> u64 {
    let ids = c.files().map(|e| e.description.file_ref());
    let ids = ids.filter(|f| f.kind == k).map(|f| f.file_id);
    ids.max().unwrap_or(0) + 1
}

fn segments(c: &Catalogue) -> Vec<FileDescription> {
    let all = c.files().map(|e| e.description.clone());
    all.filter(|d| d.kind == kind::LOG_SEGMENT).collect()
}

/// The segments no file names, in position order.
pub(super) fn uncovered(c: &Catalogue) -> Vec<FileDescription> {
    let mut open = segments(c);
    open.retain(|d| c.naming(d.file_ref()).next().is_none());
    open.sort_by_key(|d| d.range);
    open
}

fn live_outputs(c: &Catalogue) -> Vec<Out> {
    let live = c.live().map(|e| e.description.clone());
    let mut out: Vec<Out> = live
        .filter(|d| d.kind == kind::COMPACTED)
        .filter_map(|d| c.layout(d.file_ref()).cloned().map(|l| (d, l)))
        .collect();
    out.sort_by_key(|o| (o.0.range, o.0.file_id));
    out
}

fn left_out(d: &FileDescription) -> Option<LeftOut> {
    let ((_, a), (_, b)) = d.range?;
    (a < b).then_some(LeftOut {
        generation: 0,
        file_id: d.file_id,
        positions: 1,
    })
}

fn described(
    k: u8,
    file_id: u64,
    (first, last): (u64, u64),
    inputs: Vec<FileRef>,
) -> FileDescription {
    let mut hash = [k; 32];
    hash[..8].copy_from_slice(&file_id.to_le_bytes());
    FileDescription {
        kind: k,
        class: if k == kind::COMPACTED {
            FileClass::Current
        } else {
            FileClass::None
        },
        generation: 0,
        file_id,
        range: Some(((0, first), (0, last))),
        hash,
        inputs,
    }
}

/// One output, a run of its own, over `inputs`; of `facts` rows, or one for each position.
fn output(c: &Catalogue, inputs: &[FileDescription], level: u8, facts: Option<u64>) -> Out {
    let first = inputs.iter().map(|d| d.range.unwrap().0.1).min().unwrap();
    let last = inputs.iter().map(|d| d.range.unwrap().1.1).max().unwrap();
    let mut refs: Vec<_> = inputs.iter().map(FileDescription::file_ref).collect();
    refs.sort();
    let id = next_id(c, kind::COMPACTED);
    let facts = facts.unwrap_or(last - first + 1);
    let layout = CompactedLayout {
        file_id: id,
        level,
        period_start: 0,
        period_len: 86_400_000_000_000,
        run_id: id,
        run_count: 1,
        min_t: 0,
        max_reach: 0,
        first_commit_time: 1,
        last_commit_time: 2,
        fact_count: facts,
        positions: vec![(0, facts)],
        has_entries: false,
        has_set_aside: false,
        complete: true,
        name_range: None,
    };
    (described(kind::COMPACTED, id, (first, last), refs), layout)
}

pub(super) fn publish(out: Vec<Out>, mut retired: Vec<FileDescription>) -> Body {
    retired.sort_by_key(FileDescription::file_ref);
    let (published, layouts) = out.into_iter().unzip();
    Body::Publish(Publish {
        left_out: Vec::new(),
        published,
        layouts,
        retired,
    })
}

fn sealed(c: &Catalogue, n: u64) -> FileDescription {
    let ends = c.files().filter_map(|e| e.description.range.map(|r| r.1.1));
    let at = ends.max().unwrap_or(0) + 1;
    let id = next_id(c, kind::LOG_SEGMENT);
    described(kind::LOG_SEGMENT, id, (at, at + n - 1), vec![])
}

/// A segment of `n` positions past every listed one.
pub(super) fn seal(c: &Catalogue, n: u64) -> Body {
    Body::Sealed(vec![sealed(c, n)])
}

/// A run over the first `n` uncovered segments.
pub(super) fn run(c: &Catalogue, n: usize) -> Body {
    let open = uncovered(c);
    run_over(c, &open[..n.min(open.len())])
}

pub(super) fn run_over(c: &Catalogue, segments: &[FileDescription]) -> Body {
    publish(vec![output(c, segments, 0, None)], vec![])
}

/// One file of the rows of `ins`, which it retires.
pub(super) fn merge(c: &Catalogue, ins: &[Out]) -> Body {
    let old: Vec<_> = ins.iter().map(|x| x.0.clone()).collect();
    let facts = ins.iter().map(|x| x.1.fact_count).sum();
    publish(vec![output(c, &old, 1, Some(facts))], old)
}

pub(super) fn retire(x: &Out) -> Body {
    publish(vec![], vec![x.0.clone()])
}

/// The listed compacted file `file_id`.
pub(super) fn file_of(c: &Catalogue, file_id: u64) -> Out {
    let f = FileRef {
        kind: kind::COMPACTED,
        file_id,
    };
    let d = c.file(f).unwrap().description.clone();
    (d, c.layout(f).unwrap().clone())
}

/// A compacted file without a layout whose input no record lists, over the last position of the second uncovered segment, or past all.
pub(super) fn unlaid_ahead(c: &Catalogue) -> Body {
    let open = uncovered(c);
    let at = open.get(1).cloned().unwrap_or_else(|| sealed(c, 1));
    let last = at.range.unwrap().1.1;
    let id = next_id(c, kind::COMPACTED);
    let input = FileRef {
        kind: kind::COMPACTED,
        file_id: id,
    };
    Body::Publish(Publish {
        published: vec![described(
            kind::COMPACTED,
            id + 1,
            (last, last),
            vec![input],
        )],
        ..Publish::default()
    })
}

/// The loss of two positions past every listed one.
pub(super) fn lost_range(c: &Catalogue) -> Body {
    Body::LostRange(lost(&sealed(c, 2)))
}

/// The loss of the listed compacted file `file_id`.
pub(super) fn lost_file(c: &Catalogue, file_id: u64) -> Body {
    Body::LostRange(LostRange {
        positions: Some(1),
        ..lost(&file_of(c, file_id).0)
    })
}

/// The loss of a compacted file `file_id` no record lists.
pub(super) fn lost_unlisted(c: &Catalogue, file_id: u64) -> Body {
    Body::LostRange(LostRange {
        positions: Some(1),
        file_id,
        ..lost(&sealed(c, 2))
    })
}

fn lost(d: &FileDescription) -> LostRange {
    let (first, last) = d.range.unwrap();
    LostRange {
        positions: None,
        identity: first,
        first,
        last,
        file_id: d.file_id,
        offset: 64,
        length: 8,
        cause: LossCause::Corruption,
        boot_id: [0xB0; 16],
        id_floor: 1,
        time_before: Some(1),
        time_after: None,
        extends: false,
        stamp: None,
    }
}
