//! The catalogue's rule for compacted files (compaction design §3.4, invariant 14 in code), judged on the
//! catalogue's state whatever order its records came in, and C(g), the end of the compacted prefix of generation g.
//!
//! The writer judges a new publish record's shape ([`publish_shape`]) and the state it would make, by what the record
//! changes ([`JudgedCatalogue`]), and refuses a breach or an undecided state (Q-2121); a start judges the replayed
//! state whole ([`judge`]) and, when a rule cannot be decided or fails, holds runs, merges, removals and releases
//! instead of refusing the manifest. Rule 5 is not built.

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::manifest::RecordPosition;

use crate::catalogue::{Catalogue, FileEntry};
use crate::desc::{FileDescription, FileRef, kind};
use crate::layout::CompactedLayout;
use crate::record::Publish;

mod judged;

pub(crate) use judged::Step;
pub use judged::{Change, JudgedCatalogue};

/// A rule of compaction design §3.4 that the state breaks.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("compaction rule {rule} broken at {file:?}: {what}")]
pub struct Breach {
    /// The rule's number in §3.4.
    pub rule: u8,
    /// A file the breach names.
    pub file: FileRef,
    /// What is wrong.
    pub what: &'static str,
}

/// What the catalogue's state is under the rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Judgement {
    /// Rules 1 to 4 hold.
    Holds,
    /// A rule cannot be decided: a file whose record or layout the catalogue lacks. Names those files.
    Undecided(BTreeSet<FileRef>),
    /// A rule fails.
    Broken(Breach),
}

impl Judgement {
    /// Whether runs, merges, removals and releases are held (§3.4: undecided or broken at the end of a replay).
    pub fn holds_compaction(&self) -> bool {
        !matches!(self, Judgement::Holds)
    }
}

struct State<'a> {
    c: &'a Catalogue,
    unknown: BTreeSet<FileRef>,
}

impl<'a> State<'a> {
    fn layout(&mut self, f: FileRef) -> Option<&'a CompactedLayout> {
        let l = self.c.layout(f);
        if l.is_none() {
            self.unknown.insert(f);
        }
        l
    }

    fn segment_range(&mut self, f: FileRef) -> Option<Range> {
        let r = self.c.file(f).and_then(|e| range_of(&e.description));
        if r.is_none() {
            self.unknown.insert(f);
        }
        r
    }
}

type Range = (RecordPosition, RecordPosition);

/// The positions of a listed log segment.
fn range_of(d: &FileDescription) -> Option<Range> {
    d.range.filter(|_| d.kind == kind::LOG_SEGMENT)
}

fn breach(rule: u8, file: FileRef, what: &'static str) -> Judgement {
    Judgement::Broken(Breach { rule, file, what })
}

/// A compacted file with its layout.
#[derive(Clone, Copy)]
struct Laid<'a> {
    d: &'a FileDescription,
    l: &'a CompactedLayout,
}

/// The compacted files the rule covers: those a record gave a layout. A record without field 3 comes from before it
/// and is outside the rule (Q-1850).
fn compacted(c: &Catalogue) -> impl Iterator<Item = (&FileEntry, Laid<'_>)> {
    c.files()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .filter_map(|e| {
            let d = &e.description;
            c.layout(d.file_ref()).map(|l| (e, Laid { d, l }))
        })
}

/// Rule 4, shape of a file's inputs: whether they are log segments, `None` for a mixture.
fn names_segments(d: &FileDescription) -> Option<bool> {
    let logs = d
        .inputs
        .iter()
        .filter(|i| i.kind == kind::LOG_SEGMENT)
        .count();
    (logs == 0 || logs == d.inputs.len()).then_some(logs > 0)
}

/// Rule 3 for a file of a run: it lies inside the span of its input segments.
fn within_span(d: &FileDescription, inputs: &[Range]) -> bool {
    let lo = inputs.iter().map(|r| r.0).min();
    let hi = inputs.iter().map(|r| r.1).max();
    d.range
        .zip(lo.zip(hi))
        .is_some_and(|((a, b), (lo, hi))| a >= lo && b <= hi)
}

/// Judges the catalogue's state under rules 1 to 4 of §3.4.
pub fn judge(c: &Catalogue) -> Judgement {
    judge_whole(c).err().unwrap_or(Judgement::Holds)
}

/// What [`judge_whole`] finds in a state that holds.
struct Held {
    /// The replaced files.
    replaced: BTreeSet<FileRef>,
    /// Whether a [`Prefix`] passed a segment recorded lost.
    passed: bool,
}

/// [`judge`], with more of a state that holds.
fn judge_whole(c: &Catalogue) -> Result<Held, Judgement> {
    let mut s = State {
        c,
        unknown: BTreeSet::new(),
    };
    // Rule 1, one run per segment.
    let mut runs_of: BTreeMap<FileRef, BTreeSet<u64>> = BTreeMap::new();
    for (_, x) in compacted(c) {
        match names_segments(x.d) {
            None => {
                return Err(breach(
                    4,
                    x.d.file_ref(),
                    "inputs both log segments and compacted files",
                ));
            }
            Some(false) => {}
            Some(true) => {
                for i in &x.d.inputs {
                    runs_of.entry(*i).or_default().insert(x.l.run_id);
                }
            }
        }
    }
    for (seg, runs) in &runs_of {
        if runs.len() > 1 {
            return Err(breach(
                1,
                *seg,
                "a log segment named by the files of two runs",
            ));
        }
    }
    let passed = prefixes(&mut s)?;
    for (_, x) in compacted(c).filter(|(_, x)| names_segments(x.d) == Some(true)) {
        let spans: Vec<_> = x.d.inputs.iter().map(|i| s.segment_range(*i)).collect();
        let Some(spans) = spans.into_iter().collect::<Option<Vec<_>>>() else {
            continue;
        };
        if !within_span(x.d, &spans) {
            return Err(breach(
                3,
                x.d.file_ref(),
                "positions outside the span of its input segments",
            ));
        }
    }
    let replaced = replacements(c)?;
    runs(&mut s, &replaced)?;
    if s.unknown.is_empty() {
        Ok(Held { replaced, passed })
    } else {
        Err(Judgement::Undecided(s.unknown))
    }
}

/// A listed log segment of one generation: its first and last sequence and its identity.
type Segment = (u64, u64, FileRef);

/// The generation a log segment's positions lie in, and its place in it; `None` where they lie in two or it has none.
fn segment_of(d: &FileDescription) -> Option<(u32, Segment)> {
    range_of(d)
        .filter(|((g, _), (g2, _))| g == g2)
        .map(|((g, a), (_, b))| (g, (a, b, d.file_ref())))
}

/// The listed log segments of each generation, less those withdrawn, each with its first and last sequence, in
/// position order.
fn segments(c: &Catalogue) -> BTreeMap<u32, Vec<Segment>> {
    let mut by_gen: BTreeMap<u32, Vec<Segment>> = BTreeMap::new();
    let listed = c.files().filter(|e| e.withdrawn.is_none());
    for (g, s) in listed.filter_map(|e| segment_of(&e.description)) {
        by_gen.entry(g).or_default().push(s);
    }
    for segs in by_gen.values_mut() {
        segs.sort();
    }
    by_gen
}

/// The named prefix of one generation's segments.
#[derive(Default)]
struct Prefix {
    /// Its end.
    end: Option<u64>,
    /// The first segment skipped below a named one.
    skipped: Option<FileRef>,
    /// Whether it holds only because recorded losses hold a segment below a named one.
    passed: bool,
}

/// The [`Prefix`] of one generation's segments up to the first that is skipped. A
/// segment inside a named one's range counts as named (§3.4 rule 2: a copy that replaced it). One whose whole range
/// recorded losses hold is passed: a rebuild that lost the record withdrawing it lists it again (Q-13092).
fn prefix(c: &Catalogue, segs: &[Segment], named: &BTreeSet<FileRef>) -> Prefix {
    let mut spans = segs.iter().filter(|x| named.contains(&x.2)).peekable();
    // The furthest end of the named segments that start at or before `a`, those listed after it at `a` included.
    let mut reach = None;
    let recorded_lost = |f: &FileRef| c.file(*f).is_some_and(|e| c.losses_hold(&e.description));
    let mut out = Prefix::default();
    let mut skipped: Vec<FileRef> = Vec::new();
    for (a, b, f) in segs {
        while let Some(x) = spans.next_if(|x| x.0 <= *a) {
            reach = reach.max(Some(x.1));
        }
        if named.contains(f) || reach.is_some_and(|y| *b <= y) {
            if let Some(s) = skipped.iter().find(|s| !recorded_lost(s)) {
                out.skipped = Some(*s);
                return out;
            }
            out.passed |= !skipped.is_empty();
            skipped.clear();
            out.end = out.end.max(Some(*b));
        } else {
            skipped.push(*f);
        }
    }
    out
}

/// The log segments compacted files name as inputs, with a layout or without: a file a restated retirement names
/// has none, yet its inputs are compacted.
fn named_segments(c: &Catalogue) -> BTreeSet<FileRef> {
    c.inputs_of_kind(kind::LOG_SEGMENT)
        .filter(|(_, by)| by.kind == kind::COMPACTED)
        .map(|(i, _)| i)
        .collect()
}

/// Rule 2: per generation, the named segments are a prefix of the listed ones. Whether one passed a segment recorded
/// lost.
fn prefixes(s: &mut State<'_>) -> Result<bool, Judgement> {
    let named = named_segments(s.c);
    for seg in &named {
        s.segment_range(*seg);
    }
    let mut passed = false;
    for segs in segments(s.c).values() {
        let p = prefix(s.c, segs, &named);
        passed |= p.passed;
        if let Some(skipped) = p.skipped {
            return Err(breach(
                2,
                skipped,
                "a listed segment skipped below a compacted one",
            ));
        }
    }
    Ok(passed)
}

/// Rule 3 for a replacement (`spec.md` §8 Corrupt block): each compacted file retired by the record that publishes
/// another file of its run is replaced by it, which holds the same inputs, positions and counts. The replaced files.
fn replacements(c: &Catalogue) -> Result<BTreeSet<FileRef>, Judgement> {
    let mut replaced = BTreeSet::new();
    let mut by_record: BTreeMap<u64, Vec<Laid<'_>>> = BTreeMap::new();
    for (e, y) in compacted(c) {
        if let Some(epoch) = e.published {
            by_record.entry(epoch).or_default().push(y);
        }
    }
    for (e, x) in compacted(c) {
        let Some(made) = e.retired.and_then(|epoch| by_record.get(&epoch)) else {
            continue;
        };
        if replacement(x, made.iter().copied()).map_err(Judgement::Broken)? {
            replaced.insert(x.d.file_ref());
        }
    }
    Ok(replaced)
}

/// Whether one of `made`, the files the record that retires `x` publishes, in order, replaces it.
fn replacement<'a>(x: Laid<'_>, mut made: impl Iterator<Item = Laid<'a>>) -> Result<bool, Breach> {
    let Some(y) = made.find(|y| y.l.run_id == x.l.run_id && y.d.inputs == x.d.inputs) else {
        return Ok(false);
    };
    let mut tx = Totals::default();
    tx.add(x.l);
    let mut ty = Totals::default();
    ty.add(y.l);
    let place = |l: &CompactedLayout| (l.level, l.period_start, l.period_len, l.run_count);
    if y.d.class != x.d.class || y.d.range != x.d.range || place(y.l) != place(x.l) || tx != ty {
        return Err(Breach {
            rule: 3,
            file: y.d.file_ref(),
            what: "a replacement that does not hold the positions and counts of the file it replaces",
        });
    }
    Ok(true)
}

/// Rules 3 and 4 over each run id. A replaced file is outside its run: its replacement stands for it.
fn runs(s: &mut State<'_>, replaced: &BTreeSet<FileRef>) -> Result<(), Judgement> {
    let mut by_run: BTreeMap<u64, Vec<Laid<'_>>> = BTreeMap::new();
    for (_, x) in compacted(s.c).filter(|(_, x)| !replaced.contains(&x.d.file_ref())) {
        by_run.entry(x.l.run_id).or_default().push(x);
    }
    // Any file without a layout may be a missing file of any short run, so a short run is undecided rather than
    // broken; either verdict holds compaction.
    let unlaid = s.c.files().any(|e| {
        e.description.kind == kind::COMPACTED && s.c.layout(e.description.file_ref()).is_none()
    });
    for files in by_run.values() {
        let whole = run(files, |i| s.layout(i)).map_err(Judgement::Broken)?;
        if !whole {
            let first = files[0].d.file_ref();
            if !unlaid {
                return Err(breach(4, first, "fewer files of a run than its count"));
            }
            s.unknown.extend(files.iter().map(|x| x.d.file_ref()));
        }
    }
    Ok(())
}

/// Rules 3 and 4 over the files of one run id, in order and at least one: no more of them than its count, which they
/// agree on, and a merge's counts equal to its inputs' where `layout` knows each. Whether there are as many as its
/// count.
fn run<'a>(
    files: &[Laid<'_>],
    mut layout: impl FnMut(FileRef) -> Option<&'a CompactedLayout>,
) -> Result<bool, Breach> {
    let first = files[0].d.file_ref();
    let count = files[0].l.run_count;
    let bad = |rule, what| {
        Err(Breach {
            rule,
            file: first,
            what,
        })
    };
    if files.iter().any(|x| x.l.run_count != count) {
        return bad(4, "files of one run disagree on its count");
    }
    if files.len() > count as usize {
        return bad(4, "more files of a run than its count");
    }
    let whole = files.len() == count as usize;
    let inputs: BTreeSet<FileRef> = files
        .iter()
        .flat_map(|x| x.d.inputs.iter().copied())
        .collect();
    if inputs.iter().any(|i| i.kind == kind::LOG_SEGMENT) {
        return Ok(whole);
    }
    let mut sum_in = Totals::default();
    let mut known = true;
    for i in &inputs {
        match layout(*i) {
            Some(l) => sum_in.add(l),
            None => known = false,
        }
    }
    let mut sum_out = Totals::default();
    for x in files {
        sum_out.add(x.l);
    }
    if known && whole && sum_in != sum_out {
        return bad(3, "a merge whose counts differ from its inputs'");
    }
    Ok(whole)
}

#[derive(Default, PartialEq, Eq)]
struct Totals {
    facts: u128,
    per_generation: BTreeMap<u32, u128>,
}

impl Totals {
    fn add(&mut self, l: &CompactedLayout) {
        self.facts += u128::from(l.fact_count);
        for (g, n) in &l.positions {
            *self.per_generation.entry(*g).or_default() += u128::from(*n);
        }
    }
}

/// C(g) for every generation with a compacted prefix: the last position of that prefix. A catalogue that breaks
/// rule 2 has none past the first skipped segment, so a skipped segment's positions are never served from chunks.
pub fn compacted_through(c: &Catalogue) -> BTreeMap<u32, u64> {
    let named = named_segments(c);
    segments(c)
        .into_iter()
        .filter_map(|(g, segs)| prefix(c, &segs, &named).end.map(|e| (g, e)))
        .collect()
}

/// The shape of a new publish record (§3.4 rule 4): its compacted outputs are all of a run, which retires nothing,
/// all of a merge, which retires exactly the compacted files its outputs name, or all replacements, each retiring
/// one file with its inputs and positions.
pub fn publish_shape(p: &Publish) -> Result<(), Breach> {
    let outputs: Vec<_> = p
        .published
        .iter()
        .filter(|d| d.kind == kind::COMPACTED)
        .collect();
    let Some(first) = outputs.first() else {
        return Ok(());
    };
    let replaces = |o: &FileDescription, r: &FileDescription| {
        r.kind == kind::COMPACTED && r.inputs == o.inputs && r.range == o.range
    };
    if outputs
        .iter()
        .any(|o| p.retired.iter().any(|r| replaces(o, r)))
    {
        let paired = outputs.len() == p.retired.len()
            && outputs.iter().zip(&p.retired).all(|(o, r)| replaces(o, r));
        return if paired {
            Ok(())
        } else {
            Err(Breach {
                rule: 4,
                file: first.file_ref(),
                what: "a replacement record that does not retire one file per output, each with its inputs",
            })
        };
    }
    let is_run = |d: &&&FileDescription| d.inputs.iter().all(|i| i.kind == kind::LOG_SEGMENT);
    let bad = |file: FileRef, what| {
        Err(Breach {
            rule: 4,
            file,
            what,
        })
    };
    if outputs.iter().any(|d| is_run(&d) != is_run(&first)) {
        return bad(
            first.file_ref(),
            "a record publishing both a run and a merge",
        );
    }
    let retired: BTreeSet<FileRef> = p.retired.iter().map(|d| d.file_ref()).collect();
    let named: BTreeSet<FileRef> = if is_run(&first) {
        BTreeSet::new()
    } else {
        outputs
            .iter()
            .flat_map(|d| d.inputs.iter().copied())
            .collect()
    };
    if retired != named {
        return bad(
            first.file_ref(),
            "a record that does not retire exactly the compacted files its outputs name",
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
