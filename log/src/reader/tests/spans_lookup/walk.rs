//! Lookups by the summary, by one reader that lives through a log's history and by new ones, against what was written
//! and against the walk.

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;

use super::replaced::drop_last;
use super::*;

mod above;
mod histories;

#[derive(Clone, Copy, Debug)]
enum Op {
    /// Calls of so many facts each, their event times so many minutes behind the clock.
    Write(u8, u8, u16),
    /// Writes to the next seal.
    Seal,
    /// Releases so many of the lowest sealed segments, with their record.
    Release(u8),
    /// Releases the lowest sealed segments of the newest generation, above what a restore brought back.
    ReleaseOwn(u8),
    /// Removes a sealed segment with no record.
    Remove(u16),
    /// Puts a removed segment back as it was.
    Return(u16),
    /// Records every position of a sealed segment lost and removes it.
    Lose(u16),
    /// The same with a loss that is short by its first position or, if set, its last.
    LosePart(u16, bool),
    /// Records the positions of a removed segment lost: all, or all but the last, or what an earlier such record left.
    Tell(u16, bool),
    /// Replaces a sealed segment by one without its last batch, recorded lost.
    Drop(u16),
    /// Damages a byte of a sealed segment, in the part of it given.
    Damage(u16, Part, u16),
    Restore,
}

fn pick<T>(k: u16, of: &[T]) -> &T {
    &of[usize::from(k) % of.len()]
}

#[derive(Clone, Copy, Debug)]
enum Part {
    Header,
    Batches,
    Index,
    Trailer,
    /// Everything past the header, zeroed.
    Body,
    /// The file ends early.
    Cut,
}

/// The series, by bit, and the facts whose event times and positions bound a lookup.
#[derive(Clone, Copy, Debug)]
struct Ask {
    series: u8,
    times: Option<(u16, u16)>,
    above: Option<u16>,
    upto: Option<u16>,
}

fn op() -> impl Strategy<Value = Op> {
    let part = prop_oneof![
        1 => Just(Part::Header),
        3 => Just(Part::Batches),
        2 => Just(Part::Index),
        1 => Just(Part::Trailer),
        1 => Just(Part::Body),
        1 => Just(Part::Cut),
    ];
    prop_oneof![
        3 => (1u8..4, 1u8..100, prop_oneof![3 => Just(0u16), 1 => 0u16..2_000])
            .prop_map(|(n, facts, late)| Op::Write(n, facts, late)),
        4 => Just(Op::Seal),
        2 => (1u8..4).prop_map(Op::Release),
        1 => (1u8..4).prop_map(Op::ReleaseOwn),
        2 => any::<u16>().prop_map(Op::Remove),
        2 => any::<u16>().prop_map(Op::Return),
        3 => any::<u16>().prop_map(Op::Lose),
        1 => (any::<u16>(), any::<bool>()).prop_map(|(n, last)| Op::LosePart(n, last)),
        1 => (any::<u16>(), prop::bool::weighted(0.8)).prop_map(|(n, all)| Op::Tell(n, all)),
        2 => any::<u16>().prop_map(Op::Drop),
        2 => (any::<u16>(), part, any::<u16>()).prop_map(|(n, p, at)| Op::Damage(n, p, at)),
        1 => Just(Op::Restore),
    ]
}

fn ask() -> impl Strategy<Value = Ask> {
    let index = any::<u16>;
    (
        1u8..16,
        prop::option::weighted(0.7, (index(), index())),
        prop::option::weighted(0.5, index()),
        prop::option::weighted(0.2, index()),
    )
        .prop_map(|(series, times, above, upto)| Ask {
            series,
            times,
            above,
            upto,
        })
}

#[derive(Clone, Copy, Debug)]
struct Written {
    at: Position,
    series_id: u32,
    t: i64,
    bits: u64,
    file_id: u64,
    committed: i64,
}

/// The log, and everything written that no restore took away.
struct History {
    w: Timed,
    generation: u32,
    facts: Vec<Written>,
    released: BTreeSet<u64>,
    removed: BTreeSet<u64>,
    /// The removed ones' files, and those put back since.
    away: BTreeMap<u64, (SegmentName, Vec<u8>)>,
    returned: BTreeSet<u64>,
    /// Removed with all of it recorded lost.
    lost: BTreeSet<u64>,
    /// Of the removed ones, the first and last position that a record of their loss left out.
    short: BTreeMap<u64, (u64, u64)>,
    /// What the manifest records lost of each segment; it stays so when the segment is back.
    recorded: BTreeMap<u64, Vec<(u64, u64)>>,
    /// The positions of batches a segment was replaced without.
    cut: BTreeSet<Position>,
    damaged: BTreeSet<u64>,
    /// The segments in use when a restore took them away.
    dropped: BTreeSet<u64>,
}

impl History {
    fn new() -> History {
        let mut h = History {
            w: Timed::new(),
            generation: 0,
            facts: Vec::new(),
            released: BTreeSet::new(),
            removed: BTreeSet::new(),
            away: BTreeMap::new(),
            returned: BTreeSet::new(),
            lost: BTreeSet::new(),
            short: BTreeMap::new(),
            recorded: BTreeMap::new(),
            cut: BTreeSet::new(),
            damaged: BTreeSet::new(),
            dropped: BTreeSet::new(),
        };
        for _ in 0..3 {
            h.seal();
        }
        h
    }

    fn write(&mut self, facts: u8, late: u16) {
        let first = self.w.durable() + 1;
        let k = self.w.next;
        let wall = &self.w.clock.wall;
        let committed = wall.fetch_add(MINUTE, Ordering::SeqCst) + MINUTE;
        let t = committed - i64::from(late) * MINUTE;
        let row = |i: u64| ((k + i) as u32 % 4, t + i as i64, k + i);
        let items = (0..u64::from(facts)).map(|i| {
            let (series_id, t, bits) = row(i);
            fact_at(series_id, t, bits)
        });
        let items = items.collect();
        self.w.submit(items);
        self.w.next += u64::from(facts);
        let mark = self.w.mark();
        assert_eq!(mark.last_sequence, first + u64::from(facts) - 1);
        let file_id = mark.file_id;
        let generation = self.generation;
        self.facts.extend((0..u64::from(facts)).map(|i| {
            let (series_id, t, bits) = row(i);
            Written {
                at: Position {
                    generation,
                    sequence: first + i,
                },
                series_id,
                t,
                bits,
                file_id,
                committed,
            }
        }));
    }

    fn seal(&mut self) {
        self.write(1, 0);
        let open = self.w.mark().file_id;
        while self.w.mark().file_id == open {
            self.write(90, 0);
        }
        self.settle();
    }

    /// Waits until every segment below the mark's is sealed.
    fn settle(&self) {
        let below: BTreeSet<u64> = (self.facts.iter().map(|f| f.file_id))
            .filter(|id| *id < self.w.mark().file_id)
            .collect();
        let sealed = |id: &u64| self.gone(id) || self.w.sealed().iter().any(|n| n.file_id == *id);
        while !below.iter().all(sealed) {
            std::thread::yield_now();
        }
    }

    /// Whether a reader that took a fact from the segment is held back by its absence, now or before it came back.
    fn held_back(&self, id: &u64) -> bool {
        let gone = [&self.removed, &self.dropped, &self.returned];
        gone.iter().any(|of| of.contains(id)) || self.lost.contains(id) && self.beside_untold(*id)
    }

    /// The last position the segment holds.
    fn end_of(&self, id: u64) -> Option<Position> {
        let of = self.facts.iter().filter(|f| f.file_id == id);
        of.map(|f| f.at).filter(|at| !self.cut.contains(at)).max()
    }

    /// Whether the segment was taken away, by a restore apart.
    fn gone(&self, id: &u64) -> bool {
        let of = [&self.removed, &self.released, &self.lost];
        of.into_iter().any(|s| s.contains(id))
    }

    fn apply(mut self, op: Op) -> History {
        let sealed = self.w.sealed();
        match op {
            Op::Write(calls, facts, late) => {
                for _ in 0..calls {
                    self.write(facts, late);
                }
            }
            Op::Seal => self.seal(),
            Op::Release(n) | Op::ReleaseOwn(n) => {
                let own = |s: &&SegmentName| s.generation == self.generation;
                let gone: Vec<_> = match op {
                    Op::ReleaseOwn(_) => {
                        sealed.iter().filter(own).take(n.into()).copied().collect()
                    }
                    _ => sealed.iter().take(n.into()).copied().collect(),
                };
                let gone = &gone[..];
                if !gone.is_empty() {
                    let last = |n: &SegmentName| {
                        let of = self.facts.iter().filter(|f| f.file_id == n.file_id);
                        of.map(|f| f.at.sequence).max().unwrap_or(0)
                    };
                    let lasts: Vec<_> = gone.iter().map(|n| (*n, last(n))).collect();
                    record_released_through(&self.w.fs, &lasts);
                    remove(&self.w, gone);
                    self.released.extend(gone.iter().map(|n| n.file_id));
                    // What is below a release is not put back.
                    let last = gone.last().map_or(0, |n| n.file_id);
                    self.away.retain(|id, _| *id > last);
                }
            }
            Op::Remove(k) => {
                if !sealed.is_empty() {
                    let n = *pick(k, &sealed);
                    let bytes = self.w.fs.read(&self.w.path(n)).unwrap();
                    self.away.insert(n.file_id, (n, bytes));
                    remove(&self.w, &[n]);
                    self.removed.insert(n.file_id);
                    self.short.remove(&n.file_id);
                    self.returned.remove(&n.file_id);
                }
            }
            Op::Return(k) => {
                let away: Vec<u64> = self.away.keys().copied().collect();
                if !away.is_empty() {
                    let id = *pick(k, &away);
                    let (n, bytes) = self.away.remove(&id).unwrap();
                    put_back(&self.w, n, &bytes);
                    self.removed.remove(&id);
                    self.returned.insert(id);
                }
            }
            Op::Lose(k) | Op::LosePart(k, _) => {
                if !sealed.is_empty() {
                    let n = *pick(k, &sealed);
                    let of = self.facts.iter().filter(|f| f.file_id == n.file_id);
                    let of = of.filter(|f| !self.cut.contains(&f.at));
                    let of: Vec<u64> = of.map(|f| f.at.sequence).collect();
                    let (first, last) = (of[0], of[of.len() - 1]);
                    let (range, left) = match op {
                        Op::LosePart(_, true) => ((first, last - 1), Some(last)),
                        Op::LosePart(..) => ((first + 1, last), Some(first)),
                        _ => ((first, last), None),
                    };
                    if range.0 <= range.1 {
                        self.record(n.generation, n.file_id, range);
                    }
                    let into = match left {
                        Some(at) => {
                            self.short.insert(n.file_id, (at, at));
                            &mut self.removed
                        }
                        None => &mut self.lost,
                    };
                    into.insert(n.file_id);
                    self.returned.remove(&n.file_id);
                    remove(&self.w, &[n]);
                }
            }
            Op::Tell(k, all) => {
                let gone: Vec<u64> = self.removed.iter().copied().collect();
                if !gone.is_empty() {
                    self.tell(*pick(k, &gone), all);
                }
            }
            Op::Drop(k) => {
                let more = |n: &&SegmentName| {
                    let of = self.facts.iter().filter(|f| f.file_id == n.file_id);
                    let of = of.filter(|f| !self.cut.contains(&f.at));
                    let calls: BTreeSet<i64> = of.map(|f| f.committed).collect();
                    calls.len() > 1 && !self.damaged.contains(&n.file_id)
                };
                let more: Vec<_> = sealed.iter().filter(more).collect();
                if !more.is_empty() {
                    let n = **pick(k, &more);
                    let (first, last) = drop_last(&self.w, n);
                    record_lost_in(&self.w.fs, n.generation, n.file_id, (first, last));
                    self.cut.extend((first..=last).map(|sequence| Position {
                        generation: n.generation,
                        sequence,
                    }));
                }
            }
            Op::Damage(k, part, at) => {
                let whole: Vec<_> = sealed
                    .iter()
                    .filter(|n| !self.damaged.contains(&n.file_id))
                    .collect();
                if !whole.is_empty() {
                    let n = **pick(k, &whole);
                    self.damage(n, part, at);
                    self.damaged.insert(n.file_id);
                }
            }
            Op::Restore => {
                self.dropped.extend([self.w.mark().file_id]);
                self.generation += 1;
                self.away.clear();
                let kept: BTreeSet<u64> = sealed.iter().map(|n| n.file_id).collect();
                (self.w, _) = restore(self.w, self.generation);
                let mut facts = std::mem::take(&mut self.facts);
                facts.retain(|f| kept.contains(&f.file_id) || self.gone(&f.file_id));
                self.facts = facts;
            }
        }
        // A write may have filled a segment: two readers compared must not meet it before and after its seal.
        self.settle();
        self
    }

    fn tell(&mut self, id: u64, all: bool) {
        let of = self.facts.iter().filter(|f| f.file_id == id);
        let of: Vec<Position> = of.map(|f| f.at).filter(|p| !self.cut.contains(p)).collect();
        let (first, last) = (of[0], of[of.len() - 1]);
        let held = self.short.remove(&id);
        let mut span = held.unwrap_or((first.sequence, last.sequence));
        if !all && span.0 < span.1 {
            self.short.insert(id, (span.1, span.1));
            span.1 -= 1;
        } else {
            self.removed.remove(&id);
            self.away.remove(&id);
            self.lost.insert(id);
        }
        self.record(first.generation, id, span);
    }

    fn record(&mut self, generation: u32, id: u64, span: (u64, u64)) {
        record_lost_in(&self.w.fs, generation, id, span);
        self.recorded.entry(id).or_default().push(span);
    }

    /// Whether the fact's segment is gone and the manifest records its position lost.
    fn known_lost(&self, f: &Written) -> bool {
        let of = self.recorded.get(&f.file_id).into_iter().flatten();
        let mut of = of.filter(|(a, z)| (*a..=*z).contains(&f.at.sequence));
        self.gone(&f.file_id) && of.next().is_some()
    }

    fn damage(&self, n: SegmentName, part: Part, at: u16) {
        let (path, index, _, len) = index_of(&self.w, n);
        let bytes = self.w.fs.read(&path).unwrap();
        let range = match part {
            Part::Header => 0..crate::header::HEADER_LEN,
            Part::Batches => crate::header::HEADER_LEN..index,
            Part::Index => index..index + len as usize,
            Part::Trailer => bytes.len() - END_MARKER_LEN - 40..bytes.len(),
            Part::Body => {
                let zeros = vec![0; bytes.len() - crate::header::HEADER_LEN];
                return self.w.fs.poke(&path, crate::header::HEADER_LEN, &zeros);
            }
            Part::Cut => {
                let room = bytes.len() - crate::header::HEADER_LEN;
                let len = crate::header::HEADER_LEN + usize::from(at) * 8 % room;
                let f = self.w.fs.open(&path, crate::fs::OpenMode::ReadWrite);
                return f.unwrap().set_len(len as u64).unwrap();
            }
        };
        let at = range.start + usize::from(at) % range.len();
        self.w.fs.poke(&path, at, &[!bytes[at]]);
    }

    /// Whether where the lost segment `file_id` began or ended cannot be told (Q-13453): it was the last of its
    /// generation, one above it is released, one missing beside it is not accounted for or does not read, or it is the
    /// lowest above a prefix released in a newer generation too.
    fn beside_untold(&self, file_id: u64) -> bool {
        let of = |id: u64| {
            let f = self.facts.iter().find(|f| f.file_id == id);
            f.map(|f| f.at.generation)
        };
        let g = of(file_id);
        let own = |id: &u64| of(*id) == g;
        let sealed = self.w.sealed();
        let mut there = sealed.iter().map(|n| n.file_id).filter(own);
        let below = there.clone().rfind(|id| *id < file_id);
        let above = there.find(|id| *id > file_id);
        let mark = self.w.mark();
        let above = above.or((g == Some(mark.generation)).then_some(mark.file_id));
        let Some(above) = above else {
            return true;
        };
        let mut missing = self
            .removed
            .range(below.unwrap_or(0)..above)
            .filter(|id| own(id));
        let mut released = self.released.range(file_id..).filter(|id| own(id));
        let under = self.released.range(below.unwrap_or(0)..file_id).any(own);
        let newer = self.released.iter().any(|id| of(*id) > g);
        missing.next().is_some()
            || released.next().is_some()
            || (under && newer)
            || self.damaged.contains(&above)
            || below.is_some_and(|id| self.damaged.contains(&id))
    }

    /// Whether nothing could tell that positions of `file_id`, of `generation`, are missing: the segment above is of
    /// another generation, its header may not read, a release above took what was below as well, or it was the lowest of
    /// a generation whose restore these readers are not told of.
    fn untold(&self, file_id: u64, generation: u32) -> bool {
        let sealed = self.w.sealed();
        let above = sealed.iter().find(|n| n.file_id > file_id);
        let first = !(sealed.iter()).any(|n| n.file_id < file_id && n.generation == generation);
        above.map_or(self.generation, |n| n.generation) != generation
            || (first && generation > 0)
            || above.is_some_and(|n| self.damaged.contains(&n.file_id))
            || (first && self.released.iter().any(|&id| id > file_id))
    }
}

/// A reader through a history, with the segments a fact was taken from.
struct Lives {
    r: LogReader,
    took: BTreeSet<u64>,
    /// The segments its summary held after a lookup, and whether it keeps a summary from one to the next.
    knew: BTreeSet<u64>,
    kept: bool,
    under: u32,
}

impl Lives {
    fn new(r: LogReader) -> Lives {
        Lives {
            r,
            took: BTreeSet::new(),
            knew: BTreeSet::new(),
            kept: true,
            under: 0,
        }
    }

    fn walks(mut r: LogReader) -> Lives {
        r.caches.spans_off();
        Lives {
            kept: false,
            ..Lives::new(r)
        }
    }
}

impl Lives {
    /// Whether a segment is back that its summary, built while that was away, may never have met, with no gap to say
    /// so (Q-13864).
    fn unmet(&self, h: &History) -> bool {
        self.kept
            && h.returned
                .difference(&h.lost)
                .any(|id| !self.knew.contains(id))
    }
}

type Row = (Position, u32, i64);

fn row(f: &FoundFact) -> Row {
    (f.position, f.row.series_id, f.row.t)
}

/// One lookup, made again once when a segment was released, as a caller does; every range it calls complete holds
/// what was written there.
fn look(
    h: &History,
    l: &mut Lives,
    wanted: &[Wanted],
    within: Within,
    walked: Option<&Lookup>,
) -> Result<Lookup, TestCaseError> {
    let mut got = l.r.lookup_within(wanted, &NONE, within);
    if matches!(got, Err(ReaderError::Released { .. })) {
        prop_assert!(!h.released.is_empty());
        got = l.r.lookup_within(wanted, &NONE, within);
    }
    let got = match got {
        Ok(got) => got,
        Err(e) => return Err(TestCaseError::fail(format!("{e:?}"))),
    };
    let found: BTreeSet<Row> = got.facts.iter().map(row).collect();
    prop_assert_eq!(found.len(), got.facts.len());
    let in_order = got.facts.is_sorted_by_key(|f| f.position);
    prop_assert!(in_order);
    let written: BTreeMap<Row, &Written> = h
        .facts
        .iter()
        .map(|f| ((f.at, f.series_id, f.t), f))
        .collect();
    for f in &got.facts {
        let of = written.get(&row(f));
        prop_assert!(
            of.is_some_and(|w| Value::F64(w.bits) == f.row.value),
            "{:?}",
            f
        );
    }
    if l.under != h.generation {
        // It takes the segments up anew.
        (l.under, l.knew) = (h.generation, BTreeSet::new());
    }
    let took = |id: &u64| l.took.contains(id);
    let never = l.unmet(h);
    let unmet = |id: &u64| never && !(h.returned.contains(id) && l.knew.contains(id));
    for (i, w) in wanted.iter().enumerate().filter(|(i, _)| got.complete[*i]) {
        for f in &h.facts {
            let asked = f.series_id == w.series_id
                && (w.from..=w.to).contains(&f.t)
                && within.above.is_none_or(|a| f.at > a)
                && within.upto.is_none_or(|u| f.at <= u);
            if !asked || found.contains(&(f.at, f.series_id, f.t)) {
                continue;
            }
            let id = f.file_id;
            if h.released.contains(&id) {
                // Recorded lost before, to a reader that read the rest of its segment then.
                let cut = h.cut.contains(&f.at) && l.knew.contains(&id);
                prop_assert!(
                    got.released.is_some() || cut || unmet(&id),
                    "{:?} released, not said",
                    f
                );
                continue;
            }
            if h.lost.contains(&id) || h.cut.contains(&f.at) || h.known_lost(f) {
                continue;
            }
            let passed = walked.is_some_and(|c| c.complete[i]);
            let untold = h.untold(id, f.at.generation);
            let missed = (h.removed.contains(&id) && !took(&id) && (untold || passed))
                || (h.damaged.contains(&id) && untold);
            prop_assert!(
                missed || unmet(&id),
                "{f:?} is missing from the complete range {w:?}"
            );
        }
    }
    let files: BTreeMap<Position, u64> = h.facts.iter().map(|f| (f.at, f.file_id)).collect();
    l.took.extend(got.facts.iter().map(|f| files[&f.position]));
    if got.complete.contains(&false) {
        // An answer cut short may leave out facts that were read.
        let here = h.w.sealed().into_iter().map(|n| n.file_id);
        let here = here.chain([h.w.mark().file_id]);
        l.took
            .extend(here.filter(|id| l.r.caches.stood.contains_key(id)));
    }
    if let Some(spans) = l.r.caches.spans() {
        let names = spans.present().filter_map(|k| spans.name(k));
        l.knew.extend(names.map(|n| n.file_id));
    }
    l.took.retain(|id| !h.released.contains(id));
    Ok(got)
}

fn check(h: &mut History, lives: &mut [Lives; 2], ask: Ask) -> Result<(), TestCaseError> {
    let (mut from, mut to) = (i64::MIN, i64::MAX);
    if let Some((a, b)) = ask.times
        && !h.facts.is_empty()
    {
        let (a, b) = (pick(a, &h.facts).t, pick(b, &h.facts).t);
        (from, to) = (a.min(b), a.max(b));
    }
    let wanted: Vec<Wanted> = (0..4)
        .filter(|id| ask.series & (1 << id) != 0)
        .map(|series_id| Wanted {
            series_id,
            from,
            to,
        })
        .collect();
    let at = |k: Option<u16>| {
        k.filter(|_| !h.facts.is_empty())
            .map(|k| pick(k, &h.facts).at)
    };
    let within = Within {
        above: at(ask.above),
        upto: at(ask.upto),
        ..Within::default()
    };
    let mut walks = Lives::walks(h.w.reader());
    let mut fresh = Lives {
        kept: false,
        ..Lives::new(h.w.reader())
    };
    let walked = look(h, &mut walks, &wanted, within, None)?;
    let built = look(h, &mut fresh, &wanted, within, Some(&walked))?;
    // Damage at positions the bounds leave out is met by the walk alone.
    let bounded = !h.damaged.is_empty() && (ask.above.is_some() || ask.upto.is_some());
    for (built, walked) in built.complete.iter().zip(&walked.complete) {
        prop_assert!(built == walked || (*built && bounded));
    }
    if built.complete == walked.complete {
        prop_assert_eq!(&built.facts, &walked.facts);
    }
    prop_assert_eq!(built.released, walked.released);
    prop_assert_eq!(&built.listed, &walked.listed);
    for (k, l) in lives.iter_mut().enumerate() {
        let got = look(h, l, &wanted, within, Some(&walked))?;
        for (i, w) in wanted.iter().enumerate() {
            if walked.complete[i] && got.complete[i] && !l.unmet(h) {
                let of = |l: &Lookup| -> BTreeSet<Row> {
                    let all = l.facts.iter().map(row);
                    all.filter(|f| f.1 == w.series_id).collect()
                };
                prop_assert_eq!(of(&got), of(&walked));
            }
            if walked.complete[i] && !got.complete[i] {
                let stood = l.took.iter().any(|id| h.held_back(id));
                let hurt =
                    !h.damaged.is_empty() && h.damaged.len() + h.removed.len() + h.lost.len() > 1;
                // The new readers begin above the damage below the bound, where a summary that begins lower reads it.
                let under = |id| within.above.is_some_and(|a| h.end_of(id) <= Some(a));
                // The walk of one that stood begins lower too where it holds the end of a segment since cut short.
                let lower = k == 0 || !h.cut.is_empty();
                let below = lower && h.damaged.iter().any(|&id| under(id));
                prop_assert!(
                    stood || hurt || below,
                    "reader {}: {:?} is incomplete only here",
                    k,
                    w
                );
            }
        }
    }
    Ok(())
}

/// One [`LogReader::position_at`], made again once when a segment was released, as a caller does.
fn find(l: &mut Lives, at: i64) -> Result<CommitFind, ReaderError> {
    match l.r.position_at(at, &NONE) {
        Err(ReaderError::Released { .. }) => l.r.position_at(at, &NONE),
        got => got,
    }
}

/// The last position committed by a time, by readers that may hold a summary, against a new one's listing.
fn check_as_of(h: &mut History, lives: &mut [Lives; 2], at: i64) -> Result<(), TestCaseError> {
    let want = h.w.reader().position_at(at, &NONE).unwrap();
    // Q-13453: a summary cannot note the gap a lost segment leaves beside one that no longer reads.
    let beside = h.lost.iter().any(|id| h.beside_untold(*id));
    let sealed = h.w.sealed();
    // A reader that holds the trailer of one zeroed since goes by it.
    let own = |id: &u64| {
        let of = sealed.iter().find(|n| n.file_id == *id);
        of.map(|n| n.generation)
    };
    let ends = |id: &u64| {
        (0..h.generation).any(|g| h.untold(*id, g)) || own(id).is_some_and(|g| h.untold(*id, g))
    };
    let told_apart = !h.damaged.iter().any(ends);
    for (k, l) in lives.iter_mut().enumerate() {
        let stood = l.took.iter().any(|id| h.held_back(id));
        let got = match find(l, at) {
            Ok(got) => got,
            Err(ReaderError::Released { .. }) if stood => continue,
            Err(e) => return Err(TestCaseError::fail(format!("{e:?}"))),
        };
        if got.complete && want.complete && told_apart && !l.unmet(h) {
            prop_assert_eq!(got.position, want.position, "at {}", at);
            // A release below the answer may be the later record, which only the new reader has read.
            prop_assert_eq!(got.released.is_some(), want.released.is_some(), "at {}", at);
            prop_assert!(got.released <= want.released, "at {}", at);
        }
        // A gap above the answer, which a listing passes over.
        let told = !h.removed.is_empty() || stood || h.damaged.len() > 1 || (k == 0 && beside);
        prop_assert!(got.complete || !want.complete || told, "at {}", at);
    }
    Ok(())
}

const ALL: Ask = Ask {
    series: 15,
    times: None,
    above: None,
    upto: None,
};

/// The bytes of a summary: room for all, or one that is given up on the way; and the slots of its blocks, so few that a
/// history fills several, where not as many as usual.
fn spans() -> impl Strategy<Value = (usize, Option<u32>)> {
    prop_oneof![
        2 => Just((4 << 20, None)),
        2 => Just((4 << 20, Some(2))),
        1 => (300usize..600).prop_map(|cap| (cap, None)),
    ]
}

fn through(
    ops: Vec<(Op, Option<Ask>)>,
    cap: usize,
    (spans_cap, block_len): (usize, Option<u32>),
) -> Result<(), TestCaseError> {
    let mut h = History::new();
    let mut lives = [Lives::new(h.w.reader()), Lives::walks(h.w.reader())];
    for l in &mut lives {
        l.r.caches.limit(cap, PIECE);
        l.r.caches.limit_spans(spans_cap);
        l.r.caches.shorten_blocks(block_len);
    }
    for (op, ask) in ops {
        h = h.apply(op);
        if let Some(ask) = ask {
            check(&mut h, &mut lives, ask)?;
        }
    }
    check(&mut h, &mut lives, ALL)
}

/// Calls, by the index of a fact, each with what is added to its commit time.
type Times = Vec<(u16, i64)>;

/// As [`through`], with [`check_as_of`] at the times given after each step.
fn through_as_of(
    ops: Vec<(Op, Option<Ask>, Times)>,
    (spans_cap, block_len): (usize, Option<u32>),
) -> Result<(), TestCaseError> {
    let mut h = History::new();
    let mut lives = [Lives::new(h.w.reader()), Lives::walks(h.w.reader())];
    lives[0].r.caches.limit_spans(spans_cap);
    lives[0].r.caches.shorten_blocks(block_len);
    for (op, ask, times) in ops {
        h = h.apply(op);
        for (k, beside) in times {
            let at = pick(k, &h.facts).committed + beside;
            check_as_of(&mut h, &mut lives, at)?;
        }
        if let Some(ask) = ask {
            check(&mut h, &mut lives, ask)?;
        }
    }
    for at in [i64::MIN, i64::MAX] {
        check_as_of(&mut h, &mut lives, at)?;
    }
    Ok(())
}

/// Every series at the time of one fact.
fn at(k: u16) -> Option<Ask> {
    let times = Some((k, k));
    Some(Ask { times, ..ALL })
}

/// One series at every time.
fn one(upto: Option<u16>) -> Option<Ask> {
    let series = 1;
    Some(Ask {
        series,
        upto,
        ..ALL
    })
}

fn history(ops: Vec<(Op, Option<Ask>)>) {
    for block_len in [None, Some(2)] {
        through(ops.clone(), 4 << 20, (4 << 20, block_len)).unwrap();
    }
}

proptest! {
    #[test]
    fn a_lookup_through_the_spans_equals_the_walk(
        ops in prop::collection::vec((op(), prop::option::weighted(0.8, ask())), 1..16),
        // Room for all the indexes, or for few.
        cap in prop_oneof![Just(4 << 20), Just(500)],
        spans in spans(),
    ) {
        through(ops, cap, spans)?;
    }

    #[test]
    fn position_at_through_the_spans_equals_the_listing(
        ops in prop::collection::vec(
            (op(), prop::option::weighted(0.4, ask()), prop::collection::vec((any::<u16>(), -2i64..3), 0..4)),
            1..16,
        ),
        spans in spans(),
    ) {
        through_as_of(ops, spans)?;
    }
}
