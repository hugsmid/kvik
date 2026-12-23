//! Lookups by the summary, by one reader that lives through a log's history and by new ones, against what was written
//! and against the walk.

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;

use super::*;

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
    /// Records every position of a sealed segment lost and removes it.
    Lose(u16),
    /// The same with a loss that is short by its first position or, if set, its last.
    LosePart(u16, bool),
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
    ];
    prop_oneof![
        3 => (1u8..4, 1u8..100, prop_oneof![3 => Just(0u16), 1 => 0u16..2_000])
            .prop_map(|(n, facts, late)| Op::Write(n, facts, late)),
        4 => Just(Op::Seal),
        2 => (1u8..4).prop_map(Op::Release),
        1 => (1u8..4).prop_map(Op::ReleaseOwn),
        2 => any::<u16>().prop_map(Op::Remove),
        3 => any::<u16>().prop_map(Op::Lose),
        1 => (any::<u16>(), any::<bool>()).prop_map(|(n, last)| Op::LosePart(n, last)),
        2 => (any::<u16>(), part, any::<u16>()).prop_map(|(n, p, at)| Op::Damage(n, p, at)),
        1 => Just(Op::Restore),
    ]
}

fn ask() -> impl Strategy<Value = Ask> {
    let index = any::<u16>;
    (
        1u8..16,
        prop::option::weighted(0.7, (index(), index())),
        prop::option::weighted(0.2, index()),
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
    /// Removed with all of it recorded lost.
    lost: BTreeSet<u64>,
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
            lost: BTreeSet::new(),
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

    /// Whether a reader that took a fact from the segment is held back by its absence.
    fn held_back(&self, id: &u64) -> bool {
        let gone = self.removed.contains(id) || self.dropped.contains(id);
        gone || self.lost.contains(id) && self.beside_untold(*id)
    }

    /// Whether the segment was taken away, by a restore apart.
    fn gone(&self, id: &u64) -> bool {
        let of = [&self.removed, &self.released, &self.lost];
        of.into_iter().any(|s| s.contains(id))
    }

    fn apply(mut self, op: Op) -> History {
        self.settle();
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
                }
            }
            Op::Remove(k) => {
                if !sealed.is_empty() {
                    let n = *pick(k, &sealed);
                    remove(&self.w, &[n]);
                    self.removed.insert(n.file_id);
                }
            }
            Op::Lose(k) | Op::LosePart(k, _) => {
                if !sealed.is_empty() {
                    let n = *pick(k, &sealed);
                    let of = self.facts.iter().filter(|f| f.file_id == n.file_id);
                    let of: Vec<u64> = of.map(|f| f.at.sequence).collect();
                    let (first, last) = (of[0], of[of.len() - 1]);
                    let (range, into) = match op {
                        Op::LosePart(_, true) => ((first, last - 1), &mut self.removed),
                        Op::LosePart(..) => ((first + 1, last), &mut self.removed),
                        _ => ((first, last), &mut self.lost),
                    };
                    if range.0 <= range.1 {
                        record_lost_in(&self.w.fs, n.generation, n.file_id, range);
                    }
                    into.insert(n.file_id);
                    remove(&self.w, &[n]);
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
                let kept: BTreeSet<u64> = sealed.iter().map(|n| n.file_id).collect();
                (self.w, _) = restore(self.w, self.generation);
                let mut facts = std::mem::take(&mut self.facts);
                facts.retain(|f| kept.contains(&f.file_id) || self.gone(&f.file_id));
                self.facts = facts;
            }
        }
        self
    }

    fn damage(&self, n: SegmentName, part: Part, at: u16) {
        let (path, index, _, len) = index_of(&self.w, n);
        let bytes = self.w.fs.read(&path).unwrap();
        let range = match part {
            Part::Header => 0..crate::header::HEADER_LEN,
            Part::Batches => crate::header::HEADER_LEN..index,
            Part::Index => index..index + len as usize,
            Part::Trailer => bytes.len() - END_MARKER_LEN - 40..bytes.len(),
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

    /// Whether nothing could tell that `file_id` is missing: no segment lies below it, or its neighbours' positions do
    /// not say that there was one between them.
    fn untold(&self, file_id: u64) -> bool {
        let sealed = self.w.sealed();
        let below = sealed.iter().rev().find(|n| n.file_id < file_id);
        let above = sealed.iter().find(|n| n.file_id > file_id);
        let of = |n: Option<&SegmentName>| n.map_or(self.generation, |n| n.generation);
        let hurt = |n: &SegmentName| self.damaged.contains(&n.file_id);
        below.is_none()
            || of(below) != of(above)
            || below.is_some_and(hurt)
            || above.is_some_and(hurt)
    }
}

/// A reader through a history, with the segments a fact was taken from.
struct Lives {
    r: LogReader,
    took: BTreeSet<u64>,
}

impl Lives {
    fn new(r: LogReader) -> Lives {
        Lives {
            r,
            took: BTreeSet::new(),
        }
    }

    fn walks(mut r: LogReader) -> Lives {
        r.caches.spans_off();
        Lives::new(r)
    }
}

type Row = (Position, u32, i64);

fn row(f: &FoundFact) -> Row {
    (f.position, f.row.series_id, f.row.t)
}

/// One lookup, made again once when a segment was released, as a caller does; every range it calls complete holds
/// what was written there. `None` if it could not be answered.
fn look(
    h: &History,
    l: &mut Lives,
    wanted: &[Wanted],
    within: Within,
    walked: Option<&Lookup>,
) -> Result<Option<Lookup>, TestCaseError> {
    let gone = |id: &u64| h.held_back(id);
    let mut got = l.r.lookup_within(wanted, &NONE, within);
    if matches!(got, Err(ReaderError::Released { .. })) {
        prop_assert!(!h.released.is_empty());
        got = l.r.lookup_within(wanted, &NONE, within);
    }
    let got = match got {
        Ok(got) => got,
        Err(ReaderError::Released { .. }) if l.took.iter().any(gone) => {
            return Ok(None);
        }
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
    let took = |id: &u64| l.took.contains(id);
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
                prop_assert!(got.released.is_some(), "{:?} released, not said", f);
                continue;
            }
            if h.lost.contains(&id) {
                continue;
            }
            let passed = walked.is_some_and(|c| c.complete[i]);
            let missed = h.removed.contains(&id) && !took(&id) && (h.untold(id) || passed);
            prop_assert!(missed, "{f:?} is missing from the complete range {w:?}");
        }
    }
    let files: BTreeMap<Position, u64> = h.facts.iter().map(|f| (f.at, f.file_id)).collect();
    l.took.extend(got.facts.iter().map(|f| files[&f.position]));
    l.took.retain(|id| !h.released.contains(id));
    Ok(Some(got))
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
    let mut fresh = Lives::new(h.w.reader());
    let walked = look(h, &mut walks, &wanted, within, None)?.unwrap();
    let built = look(h, &mut fresh, &wanted, within, Some(&walked))?.unwrap();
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
        let Some(got) = look(h, l, &wanted, within, Some(&walked))? else {
            continue;
        };
        for (i, w) in wanted.iter().enumerate() {
            if walked.complete[i] && got.complete[i] {
                let of = |l: &Lookup| -> BTreeSet<Row> {
                    let all = l.facts.iter().map(row);
                    all.filter(|f| f.1 == w.series_id).collect()
                };
                prop_assert_eq!(of(&got), of(&walked));
            }
            if walked.complete[i] && !got.complete[i] {
                let stood = l.took.iter().any(|id| h.held_back(id));
                let hurt = !h.damaged.is_empty() && !(h.removed.is_empty() && h.lost.is_empty());
                prop_assert!(
                    stood || hurt,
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
    for (k, l) in lives.iter_mut().enumerate() {
        let stood = l.took.iter().any(|id| h.held_back(id));
        let got = match find(l, at) {
            Ok(got) => got,
            Err(ReaderError::Released { .. }) if stood => continue,
            Err(e) => return Err(TestCaseError::fail(format!("{e:?}"))),
        };
        if got.complete && want.complete {
            prop_assert_eq!(got.position, want.position, "at {}", at);
            // A release below the answer may be the later record, which only the new reader has read.
            prop_assert_eq!(got.released.is_some(), want.released.is_some(), "at {}", at);
            prop_assert!(got.released <= want.released, "at {}", at);
        }
        // A gap above the answer, which a listing passes over.
        let told = !h.removed.is_empty() || stood || (k == 0 && beside);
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

fn history(ops: Vec<(Op, Option<Ask>)>) {
    for block_len in [None, Some(2)] {
        through(ops.clone(), 4 << 20, (4 << 20, block_len)).unwrap();
    }
}

#[test]
fn a_segment_of_an_older_generation_released_after_a_restore_is_released() {
    history(vec![(Op::Restore, Some(ALL)), (Op::Release(1), None)]);
}

#[test]
fn a_segment_released_above_the_restored_ones_is_released() {
    let write = (Op::Write(3, 40, 0), None);
    history(vec![
        write,
        (Op::Seal, None),
        (Op::Restore, None),
        write,
        (Op::Seal, None),
        write,
        (Op::Seal, Some(ALL)),
        (Op::ReleaseOwn(1), Some(ALL)),
    ]);
    // The one below it is damaged once it is in the summary.
    history(vec![
        (Op::Restore, Some(ALL)),
        (Op::Damage(17, Part::Header, 0), None),
        (Op::Seal, Some(ALL)),
        (Op::ReleaseOwn(1), None),
    ]);
    // One of the two is not in the summary yet.
    history(vec![
        (Op::Restore, None),
        (Op::Seal, None),
        (Op::Write(1, 1, 0), Some(ALL)),
        (Op::Seal, None),
        (Op::ReleaseOwn(2), None),
    ]);
}

#[test]
fn a_release_of_every_sealed_segment_is_said() {
    history(vec![(Op::Restore, None), (Op::Release(3), None)]);
}

/// Between them one is gone with no record, and the summary holds none of them.
#[test]
fn segments_released_below_and_above_one_that_is_gone_are_released() {
    history(vec![
        (Op::Write(1, 24, 0), None),
        (
            Op::Release(2),
            Some(Ask {
                upto: Some(0),
                ..ALL
            }),
        ),
        (Op::Remove(0), None),
        (Op::Seal, None),
        (Op::Release(1), None),
    ]);
}

/// Facts were taken from the last of the three segments alone.
#[test]
fn a_segment_gone_just_above_a_released_prefix_leaves_with_it() {
    for k in 700..740 {
        let at = |k| Ask {
            series: 1,
            times: Some((k, k + 3)),
            ..ALL
        };
        history(vec![
            (Op::Restore, Some(at(2_000))),
            (Op::Remove(1), None),
            (Op::Release(1), Some(at(k))),
        ]);
    }
}

/// Q-13452: the map taken under the mark is dropped, and the gap after the segment cannot be judged (Q-7517).
#[test]
fn a_segment_mapped_under_the_mark_and_sealed_with_a_damaged_trailer_reads_as_in_a_new_reader() {
    let one = Ask { series: 1, ..ALL };
    history(vec![
        (Op::Write(2, 4, 0), Some(one)),
        (Op::Seal, None),
        (Op::Damage(27, Part::Trailer, 0), None),
    ]);
}

/// Q-13453: the summary has known where the damaged segment ended, so that it cannot note the gap beside it.
#[test]
fn a_segment_lost_beside_one_that_no_longer_reads_holds_back_a_reader_with_a_summary() {
    let mut h = History::new();
    let mut lives = [Lives::new(h.w.reader()), Lives::walks(h.w.reader())];
    let first = Ask {
        series: 1,
        times: Some((0, 0)),
        ..ALL
    };
    for (op, ask) in [
        (Op::Damage(0, Part::Header, 0), None),
        (Op::Seal, None),
        (Op::Seal, Some(first)),
        (Op::Damage(56_655, Part::Trailer, 0), None),
        (Op::Seal, None),
        (Op::ReleaseOwn(1), None),
    ] {
        h = h.apply(op);
        if let Some(ask) = ask {
            check(&mut h, &mut lives, ask).unwrap();
        }
    }
    let at = h.facts[0].committed;
    check_as_of(&mut h, &mut lives, at).unwrap();
    h = h.apply(Op::Lose(21_534));
    let id = *h.lost.first().unwrap();
    assert!(lives.iter().all(|l| !l.took.contains(&id)));
    for at in [i64::MIN, i64::MAX] {
        check_as_of(&mut h, &mut lives, at).unwrap();
    }
    assert!(h.w.reader().position_at(i64::MIN, &NONE).unwrap().complete);
    let [by_summary, by_walk] = &mut lives;
    assert!(!find(by_summary, i64::MIN).unwrap().complete);
    assert!(find(by_walk, i64::MIN).unwrap().complete);
}

/// Q-13453: the released prefix has one end for all generations, here that of the newer one.
#[test]
fn a_segment_lost_above_a_prefix_released_in_two_generations_holds_back_only_readers_that_took_from_it()
 {
    let one = Ask { series: 1, ..ALL };
    let mut h = History::new();
    let mut lives = [Lives::new(h.w.reader()), Lives::walks(h.w.reader())];
    for (op, ask) in [
        (Op::Seal, None),
        (Op::Restore, Some(one)),
        (Op::Release(1), None),
        (Op::Seal, None),
        (Op::ReleaseOwn(1), Some(one)),
        (Op::Lose(0), None),
    ] {
        h = h.apply(op);
        if let Some(ask) = ask {
            check(&mut h, &mut lives, ask).unwrap();
        }
    }
    let id = *h.lost.first().unwrap();
    let mark = h.w.mark().segment();
    for at in [i64::MIN, i64::MAX] {
        check_as_of(&mut h, &mut lives, at).unwrap();
    }
    check(&mut h, &mut lives, ALL).unwrap();
    for l in &mut lives {
        assert!(l.took.contains(&id));
        assert!(!l.r.wholly_lost(id, 0, mark).unwrap());
        assert!(!find(l, i64::MIN).unwrap().complete);
    }
    let mut new = h.w.reader();
    assert!(new.position_at(i64::MIN, &NONE).unwrap().complete);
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
        (spans_cap, block_len) in spans(),
    ) {
        let mut h = History::new();
        let mut lives = [Lives::new(h.w.reader()), Lives::walks(h.w.reader())];
        lives[0].r.caches.limit_spans(spans_cap);
        lives[0].r.caches.shorten_blocks(block_len);
        for (op, ask, times) in ops {
            h = h.apply(op);
            for (k, beside) in times {
                // The commit time of its call, or near it.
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
    }
}
