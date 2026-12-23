//! A catalogue with its verdict, kept by judging what each record changes.
//!
//! While the rule holds, a seal or publish is judged against a small state ([`Holding`]) and the files the record
//! names. That path proves only that the rule still holds; whatever it cannot prove, the full judge decides, so a
//! breach, the order breaches are found in and the undecided files are always [`super::judge`]'s (Q-13478).

use std::cell::Cell;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    Judgement, Laid, Segment, compacted, judge_whole, named_segments, names_segments, prefix,
    range_of, replacement, run, segment_of, segments, within_span,
};
use crate::catalogue::{Catalogue, CatalogueError};
use crate::desc::{FileDescription, FileRef, kind};
use crate::layout::CompactedLayout;
use crate::record::{Body, Record, record_type};

/// What a record changed for the rule for compacted files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// Nothing the rule reads.
    Untouched,
    /// The rule held and still holds, shown from the files the record names.
    StillHolds {
        /// The log segments that joined the compacted prefix of their generation.
        covered: Vec<FileRef>,
        /// The files no earlier record named.
        entered: Vec<FileRef>,
        /// The files the record retired.
        retired: Vec<FileRef>,
    },
    /// The whole catalogue was judged.
    JudgedInFull,
}

/// A catalogue and what [`super::judge`] says of it.
#[derive(Debug)]
pub struct JudgedCatalogue {
    catalogue: Catalogue,
    verdict: Judgement,
    /// Present exactly while the verdict is [`Judgement::Holds`] and rests on no recorded loss (Q-13092).
    holding: Option<Holding>,
    visited: AtomicU64,
}

impl Clone for JudgedCatalogue {
    fn clone(&self) -> Self {
        Self {
            catalogue: self.catalogue.clone(),
            verdict: self.verdict.clone(),
            holding: self.holding.clone(),
            visited: AtomicU64::new(self.visited()),
        }
    }
}

/// [`JudgedCatalogue::visited`] is not compared.
impl PartialEq for JudgedCatalogue {
    fn eq(&self, o: &Self) -> bool {
        self.catalogue == o.catalogue && self.verdict == o.verdict && self.holding == o.holding
    }
}

impl Eq for JudgedCatalogue {}

/// The state of a catalogue under which rules 1 to 4 hold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Holding {
    generations: BTreeMap<u32, Generation>,
    /// Each run id with its files, replaced files left out.
    runs: BTreeSet<(u64, FileRef)>,
}

/// The listed segments of one generation: under rule 2 the compacted ones are a prefix.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Generation {
    /// The segments past the prefix. Each ends above `through`.
    uncovered: BTreeSet<Segment>,
    /// The last segment of the prefix.
    last: Option<Segment>,
    /// C(g). A segment covered by a named one ends at or below it, so this is also the furthest end of a named one.
    through: Option<u64>,
}

/// What a record does to one [`Generation`].
struct Advance {
    listed: BTreeSet<Segment>,
    covered: Vec<Segment>,
    through: Option<u64>,
}

/// What a record that leaves the rule holding does to a [`Holding`].
pub(crate) struct Delta {
    generations: BTreeMap<u32, Advance>,
    joined: Vec<(u64, FileRef)>,
    left: Vec<(u64, FileRef)>,
    entered: Vec<FileRef>,
    retired: Vec<FileRef>,
}

/// How a record not yet applied is judged.
pub(crate) enum Step {
    Untouched,
    StillHolds(Delta),
    Full,
}

impl JudgedCatalogue {
    /// Judges `catalogue` in full.
    pub fn new(catalogue: Catalogue) -> Self {
        let mut j = Self {
            catalogue,
            verdict: Judgement::Holds,
            holding: None,
            visited: AtomicU64::new(0),
        };
        j.judge_in_full();
        j
    }

    /// The catalogue.
    pub fn catalogue(&self) -> &Catalogue {
        &self.catalogue
    }

    /// What [`super::judge`] says of the catalogue.
    pub fn verdict(&self) -> &Judgement {
        &self.verdict
    }

    /// What [`super::compacted_through`] says of the catalogue.
    pub fn compacted_through(&self) -> BTreeMap<u32, u64> {
        match &self.holding {
            Some(h) => h
                .generations
                .iter()
                .filter_map(|(g, s)| s.through.map(|e| (*g, e)))
                .collect(),
            None => super::compacted_through(&self.catalogue),
        }
    }

    /// The file entries judging has looked at so far; a full judge counts each file once.
    pub fn visited(&self) -> u64 {
        self.visited.load(Ordering::Relaxed)
    }

    /// Applies one record and judges what it changes. On an error nothing changes.
    pub fn apply(&mut self, r: &Record) -> Result<Change, CatalogueError> {
        let step = self.step(r);
        self.apply_step(r, step)
    }

    /// Applies `records` in order and gives what each changed, or `None` where one took the full judge, which then runs
    /// once, after the last. After an error the catalogue is of no use.
    pub fn apply_all(&mut self, records: &[Record]) -> Result<Option<Vec<Change>>, CatalogueError> {
        let mut changes = Vec::with_capacity(records.len());
        for (i, r) in records.iter().enumerate() {
            let step = self.step(r);
            if matches!(step, Step::Full) {
                for r in &records[i..] {
                    self.catalogue.apply(r)?;
                }
                self.judge_in_full();
                return Ok(None);
            }
            changes.push(self.apply_step(r, step)?);
        }
        Ok(Some(changes))
    }

    /// Applies `r`, for which [`JudgedCatalogue::step`] gave `step` on this state.
    pub(crate) fn apply_step(&mut self, r: &Record, step: Step) -> Result<Change, CatalogueError> {
        self.catalogue.apply(r)?;
        Ok(match (step, &mut self.holding) {
            (Step::Untouched, _) => Change::Untouched,
            (Step::StillHolds(d), Some(h)) => h.advance(d),
            (Step::StillHolds(_), None) | (Step::Full, _) => {
                self.judge_in_full();
                Change::JudgedInFull
            }
        })
    }

    /// A copy with `r` applied, judged in full.
    pub(crate) fn after(&self, r: &Record) -> Result<Self, CatalogueError> {
        let mut after = self.clone();
        after.apply_step(r, Step::Full)?;
        self.visited.store(after.visited(), Ordering::Relaxed);
        Ok(after)
    }

    /// How `r` is to be judged; it need not be one the catalogue accepts.
    pub(crate) fn step(&self, r: &Record) -> Step {
        match &r.body {
            Body::Publish(_) | Body::Sealed(_) => self
                .holding
                .as_ref()
                .and_then(|h| self.delta(h, r))
                .map_or(Step::Full, Step::StillHolds),
            // A rebuild in place describes a listed segment anew.
            Body::Acknowledgement(a) if a.restated.is_some() => Step::Full,
            Body::Other {
                record_type: record_type::RESTORE,
                ..
            } => Step::Full,
            // A withdrawn segment leaves rule 2.
            Body::Other { record_type: t, .. } if *t == record_type::SEGMENT_WITHDRAWN => {
                Step::Full
            }
            // What the recorded losses hold may decide rule 2 (Q-13092).
            Body::LostRange(_) | Body::Acknowledgement(_) | Body::Rebuild(_)
                if self.holding.is_none() =>
            {
                Step::Full
            }
            // These enter no file and describe none anew.
            Body::Empty
            | Body::LostRange(_)
            | Body::Acknowledgement(_)
            | Body::Rebuild(_)
            | Body::Other { .. } => Step::Untouched,
        }
    }

    fn delta(&self, h: &Holding, r: &Record) -> Option<Delta> {
        let visited = Cell::new(0);
        let d = delta(&self.catalogue, h, r, &visited);
        self.visited.fetch_add(visited.get(), Ordering::Relaxed);
        d
    }

    fn judge_in_full(&mut self) {
        let c = &self.catalogue;
        (self.verdict, self.holding) = match judge_whole(c) {
            Ok(held) => (
                Judgement::Holds,
                (!held.passed).then(|| Holding::of(c, &held.replaced)),
            ),
            Err(j) => (j, None),
        };
        *self.visited.get_mut() += c.files().count() as u64;
    }
}

impl Holding {
    /// The state of a catalogue that holds, whose replaced files are `replaced`.
    fn of(c: &Catalogue, replaced: &BTreeSet<FileRef>) -> Self {
        let named = named_segments(c);
        let generations = segments(c)
            .into_iter()
            .map(|(g, mut segs)| {
                let through = prefix(c, &segs, &named).end;
                let covered = segs.partition_point(|s| through.is_some_and(|e| s.1 <= e));
                let uncovered = segs.split_off(covered).into_iter().collect();
                let last = segs.last().copied();
                let state = Generation {
                    uncovered,
                    last,
                    through,
                };
                (g, state)
            })
            .collect();
        let runs = compacted(c)
            .map(|(_, x)| (x.l.run_id, x.d.file_ref()))
            .filter(|(_, f)| !replaced.contains(f))
            .collect();
        Self { generations, runs }
    }

    fn advance(&mut self, d: Delta) -> Change {
        let mut covered = Vec::new();
        for (g, a) in d.generations {
            let s = self.generations.entry(g).or_default();
            s.uncovered.extend(a.listed);
            for x in &a.covered {
                s.uncovered.remove(x);
            }
            s.last = a.covered.last().copied().or(s.last);
            s.through = a.through;
            covered.extend(a.covered.iter().map(|x| x.2));
        }
        for x in &d.left {
            self.runs.remove(x);
        }
        self.runs.extend(d.joined);
        Change::StillHolds {
            covered,
            entered: d.entered,
            retired: d.retired,
        }
    }
}

impl Generation {
    /// Rule 2 once `listed` are listed and `named` named as inputs: what joins the prefix, `None` where it cannot
    /// be shown to stay one. Looks past the segments that join it only as far as `through` reaches.
    fn step(
        &self,
        listed: BTreeSet<Segment>,
        named: &BTreeSet<Segment>,
        visited: &Cell<u64>,
    ) -> Option<Advance> {
        if self.last.is_some_and(|l| listed.first() < Some(&l)) && !listed.is_empty() {
            return None;
        }
        // One at or below `last` is in the prefix already.
        let mut spans = named.iter().filter(|s| Some(**s) > self.last).peekable();
        let mut through = self.through;
        let mut covered = Vec::new();
        let mut rest = self
            .uncovered
            .union(&listed)
            .inspect(|_| visited.set(visited.get() + 1))
            .peekable();
        while let Some(s) = rest.peek().copied() {
            while let Some(x) = spans.next_if(|x| x.0 <= s.0) {
                through = through.max(Some(x.1));
            }
            if !named.contains(s) && through.is_none_or(|e| s.1 > e) {
                break;
            }
            covered.push(*s);
            rest.next();
        }
        if spans.next().is_some()
            || rest
                .take_while(|s| Some(s.0) <= through)
                .any(|s| Some(s.1) <= through)
        {
            return None;
        }
        Some(Advance {
            listed,
            covered,
            through,
        })
    }
}

/// The catalogue with the files a record enters.
struct After<'a> {
    c: &'a Catalogue,
    entered: BTreeMap<FileRef, &'a FileDescription>,
    layouts: BTreeMap<FileRef, &'a CompactedLayout>,
    visited: &'a Cell<u64>,
}

impl<'a> After<'a> {
    fn description(&self, f: FileRef) -> Option<&'a FileDescription> {
        self.visited.set(self.visited.get() + 1);
        match self.entered.get(&f) {
            Some(d) => Some(d),
            None => self.c.file(f).map(|e| &e.description),
        }
    }

    fn laid(&self, f: FileRef) -> Option<Laid<'a>> {
        let d = self.description(f)?;
        let l = match self.layouts.get(&f) {
            Some(l) => l,
            None => self.c.layout(f)?,
        };
        Some(Laid { d, l })
    }

    /// The compacted files the record publishes, in order.
    fn outputs(&self) -> impl Iterator<Item = Laid<'a>> + '_ {
        self.entered
            .iter()
            .filter(|(f, _)| f.kind == kind::COMPACTED)
            .filter_map(|(f, d)| self.layouts.get(f).map(|l| Laid { d, l }))
    }
}

/// What the seal or publish `r` does to the state `h` of `c`, if the rule can be shown to hold after it.
fn delta(c: &Catalogue, h: &Holding, r: &Record, visited: &Cell<u64>) -> Option<Delta> {
    let (published, retired, layouts): (&[_], &[_], &[_]) = match &r.body {
        Body::Publish(p) => (&p.published, &p.retired, &p.layouts),
        Body::Sealed(s) => (s, &[], &[]),
        _ => return None,
    };
    let mut after = After {
        c,
        entered: BTreeMap::new(),
        layouts: BTreeMap::new(),
        visited,
    };
    for l in layouts {
        after.layouts.entry(l.file_ref()).or_insert(l);
    }
    for d in published {
        let f = d.file_ref();
        visited.set(visited.get() + 1);
        // A listing of a retired or lost file again changes its liveness, and its inputs' (Q-12876).
        if f.kind == kind::COMPACTED && c.lists_again(d) {
            return None;
        }
        if c.file(f).is_none() {
            let unlaid = f.kind == kind::COMPACTED && !after.layouts.contains_key(&f);
            if unlaid || after.entered.insert(f, d).is_some() {
                return None;
            }
        }
    }
    // A layout given to a listed file that had none brings it under the rule.
    if after
        .layouts
        .keys()
        .any(|f| !after.entered.contains_key(f) && c.layout(*f).is_none())
    {
        return None;
    }
    let mut gone = BTreeSet::new();
    let mut left = Vec::new();
    for d in retired {
        let f = d.file_ref();
        if after.entered.contains_key(&f) {
            return None;
        }
        visited.set(visited.get() + 1);
        let Some(e) = c.file(f) else {
            // A retirement alone gives a compacted file no layout, yet its inputs count as compacted.
            if f.kind == kind::COMPACTED {
                return None;
            }
            after.entered.insert(f, d);
            gone.insert(f);
            continue;
        };
        if !e.is_live() || !gone.insert(f) {
            continue;
        }
        if let Some(x) = after.laid(f).filter(|_| f.kind == kind::COMPACTED)
            && replacement(x, after.outputs()).ok()?
        {
            left.push((x.l.run_id, f));
        }
    }
    let named = named_by_runs(&after)?;
    let joined: Vec<_> = after
        .outputs()
        .map(|x| (x.l.run_id, x.d.file_ref()))
        .collect();
    runs_hold(&after, h, &joined, &left)?;

    let mut listed: BTreeMap<u32, BTreeSet<Segment>> = BTreeMap::new();
    for (g, s) in after.entered.values().filter_map(|d| segment_of(d)) {
        listed.entry(g).or_default().insert(s);
    }
    let touched: BTreeSet<u32> = listed.keys().chain(named.keys()).copied().collect();
    let (none, unlisted) = (BTreeSet::new(), Generation::default());
    let mut generations = BTreeMap::new();
    for g in touched {
        let a = h.generations.get(&g).unwrap_or(&unlisted).step(
            listed.remove(&g).unwrap_or_default(),
            named.get(&g).unwrap_or(&none),
            visited,
        )?;
        generations.insert(g, a);
    }
    Some(Delta {
        generations,
        joined,
        left,
        entered: after.entered.keys().copied().collect(),
        retired: gone.into_iter().collect(),
    })
}

/// Rules 1 and 4 for the segments the record's runs name and rule 3 for the files' spans; the segments, by
/// generation. One that lies in two generations is outside rule 2.
fn named_by_runs(after: &After<'_>) -> Option<BTreeMap<u32, BTreeSet<Segment>>> {
    let mut named: BTreeMap<u32, BTreeSet<Segment>> = BTreeMap::new();
    let mut run_of: BTreeMap<FileRef, u64> = BTreeMap::new();
    for x in after.outputs() {
        if !names_segments(x.d)? {
            continue;
        }
        let mut ranges = Vec::with_capacity(x.d.inputs.len());
        for i in &x.d.inputs {
            let d = after.description(*i)?;
            ranges.push(range_of(d)?);
            match run_of.entry(*i) {
                Entry::Occupied(run) if *run.get() != x.l.run_id => return None,
                Entry::Occupied(_) => continue,
                Entry::Vacant(run) => run.insert(x.l.run_id),
            };
            let mut namers = after.c.naming(*i).filter(|f| f.kind == kind::COMPACTED);
            if namers.any(|f| after.laid(f).is_some_and(|y| y.l.run_id != x.l.run_id)) {
                return None;
            }
            if let Some((g, s)) = segment_of(d) {
                named.entry(g).or_default().insert(s);
            }
        }
        if !within_span(x.d, &ranges) {
            return None;
        }
    }
    Some(named)
}

/// Rules 3 and 4 over the runs whose files the record changes.
fn runs_hold(
    after: &After<'_>,
    h: &Holding,
    joined: &[(u64, FileRef)],
    left: &[(u64, FileRef)],
) -> Option<()> {
    let touched: BTreeSet<u64> = joined.iter().chain(left).map(|(run, _)| *run).collect();
    for id in touched {
        let files: BTreeSet<FileRef> = h
            .runs
            .range((id, FileRef::LEAST)..=(id, FileRef::GREATEST))
            .filter(|x| !left.contains(x))
            .chain(joined.iter().filter(|(run, _)| *run == id))
            .map(|(_, f)| *f)
            .collect();
        let files: Vec<_> = files
            .into_iter()
            .map(|f| after.laid(f))
            .collect::<Option<_>>()?;
        if files.is_empty() {
            continue;
        }
        let mut unknown = false;
        let whole = run(&files, |i| {
            let l = after.laid(i).map(|x| x.l);
            unknown |= l.is_none();
            l
        });
        if whole != Ok(true) || unknown {
            return None;
        }
    }
    Some(())
}
