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
    /// Puts a removed segment back as it was.
    Return(u16),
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
        2 => any::<u16>().prop_map(Op::Return),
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
        let sealed = |id: &u64| {
            let gone = self.removed.contains(id) || self.released.contains(id);
            gone || self.w.sealed().iter().any(|n| n.file_id == *id)
        };
        while !below.iter().all(sealed) {
            std::thread::yield_now();
        }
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
                self.facts.retain(|f| {
                    let id = &f.file_id;
                    kept.contains(id) || self.removed.contains(id) || self.released.contains(id)
                });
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

    /// Whether a reader that took a fact from `file_id` may have found it gone.
    fn gone(&self, file_id: &u64) -> bool {
        [&self.removed, &self.dropped, &self.returned]
            .iter()
            .any(|of| of.contains(file_id))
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
        self.kept && !h.returned.is_subset(&self.knew)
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
                prop_assert!(
                    got.released.is_some() || unmet(&id),
                    "{:?} released, not said",
                    f
                );
                continue;
            }
            let passed = walked.is_some_and(|c| c.complete[i]);
            let missed = h.removed.contains(&id) && !took(&id) && (h.untold(id) || passed);
            prop_assert!(
                missed || unmet(&id),
                "{f:?} is missing from the complete range {w:?}"
            );
        }
    }
    let files: BTreeMap<Position, u64> = h.facts.iter().map(|f| (f.at, f.file_id)).collect();
    l.took.extend(got.facts.iter().map(|f| files[&f.position]));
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
                let gone = |id| h.gone(id);
                let stood = l.took.iter().any(gone);
                let hurt = !h.damaged.is_empty() && !h.removed.is_empty();
                // The new readers begin above the damage below the bound, where a summary that begins lower reads it.
                let below = k == 0 && !h.damaged.is_empty() && ask.above.is_some();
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
    for l in lives {
        let gone = |id| h.gone(id);
        let stood = l.took.iter().any(gone);
        let got = match find(l, at) {
            Ok(got) => got,
            Err(ReaderError::Released { .. }) if stood => continue,
            Err(e) => return Err(TestCaseError::fail(format!("{e:?}"))),
        };
        if got.complete && want.complete && !l.unmet(h) {
            prop_assert_eq!(got.position, want.position, "at {}", at);
            // A release below the answer may be the later record, which only the new reader has read.
            prop_assert_eq!(got.released.is_some(), want.released.is_some(), "at {}", at);
            prop_assert!(got.released <= want.released, "at {}", at);
        }
        // A gap above the answer, which a listing passes over.
        let told = !h.removed.is_empty() || stood;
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

/// The one gone with no record is of an older generation, and the reader stood before both.
#[test]
fn a_segment_released_above_one_of_before_a_restore_that_is_gone_is_released() {
    let ask = Ask { series: 1, ..ALL };
    let ops = |times, k| {
        vec![
            (Op::Restore, Some(Ask { times, ..ask })),
            (Op::Remove(k), None),
            (Op::Damage(8_351, Part::Trailer, 0), None),
            (Op::Seal, Some(ask)),
            (Op::ReleaseOwn(1), None),
        ]
    };
    // The second reads facts of the one that goes.
    for (times, k) in [Some((0, 0)), None]
        .into_iter()
        .flat_map(|t| (0..3).map(move |k| (t, k)))
    {
        history(ops(times, k));
        let whole = ops(times, k).into_iter();
        history(whole.filter(|o| !matches!(o.0, Op::Damage(..))).collect());
    }
    history(vec![
        (Op::Seal, None),
        (Op::Restore, None),
        (
            Op::Seal,
            Some(Ask {
                upto: Some(11_085),
                ..ask
            }),
        ),
        (Op::Write(2, 68, 0), None),
        (Op::Remove(9_394), None),
        (Op::Seal, None),
        (Op::ReleaseOwn(1), None),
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

/// Q-13864: it was found back by a [`LogReader::position_at`], which builds no summary, and was gone again when a lookup
/// built one.
#[test]
fn a_segment_gone_again_before_the_summary_is_built_is_read_once_it_is_back() {
    for block_len in [None, Some(2)] {
        let ops = vec![
            (Op::Remove(0), one(Some(0)), vec![]),
            (Op::Release(1), None, vec![]),
            (Op::Remove(0), None, vec![(0, 0)]),
            (Op::Return(0), None, vec![(0, 0)]),
            (Op::Remove(0), None, vec![]),
            (Op::Seal, one(None), vec![]),
            (Op::Return(0), one(None), vec![]),
        ];
        through_as_of(ops, (4 << 20, block_len)).unwrap();
    }
}

/// Q-13864: after a restore, before anything is written, the mark names no segment, and the last one is above it.
#[test]
fn the_last_segment_that_is_back_under_a_mark_of_no_segment_is_read() {
    history(vec![
        (Op::Restore, at(0)),
        (Op::Remove(1), at(800)),
        (Op::Return(0), None),
        (Op::Remove(2), at(800)),
        (Op::Return(0), None),
    ]);
    let ops = vec![
        (Op::Restore, None, vec![]),
        (Op::Return(0), one(Some(0)), vec![]),
        (Op::Remove(9_346), None, vec![(25_956, 0)]),
        (Op::Return(0), None, vec![]),
        (Op::Remove(33_689), one(None), vec![]),
        (Op::Return(0), None, vec![]),
    ];
    through_as_of(ops, (4 << 20, None)).unwrap();
}

/// Q-13864: no lookup met that the lowest was gone before another, back, had the summary built again.
#[test]
fn a_segment_gone_unnoticed_when_the_summary_is_built_again_is_read_once_it_is_back() {
    history(vec![
        (Op::Seal, at(800)),
        (Op::Remove(0), None),
        (Op::Remove(1), at(1_500)),
        (Op::Return(1), at(1_500)),
        (Op::Return(0), Some(ALL)),
    ]);
}

/// The newest whole segment that ends at or below `bound`, or 0, and whether every segment there above it is whole and
/// none that holds a position above `bound` was removed: a new reader then has no reason to call a range incomplete.
fn above_whole(h: &History, bound: Position) -> (u64, bool) {
    let mut ends: BTreeMap<u64, Position> = BTreeMap::new();
    for f in &h.facts {
        let end = ends.entry(f.file_id).or_default();
        *end = f.at.max(*end);
    }
    let there = |id: &u64| !(h.removed.contains(id) || h.released.contains(id));
    let sound = |id: &u64| there(id) && !h.damaged.contains(id);
    let below = ends.iter().rev();
    let mut below = below.filter(|(id, end)| **end <= bound && sound(id));
    let from = below.next().map_or(0, |e| *e.0);
    let hurt = |id: &u64| *id > from && there(id) && h.damaged.contains(id);
    let lost = |id: &u64, end: &Position| h.removed.contains(id) && *end > bound;
    (
        from,
        !ends.iter().any(|(id, end)| lost(id, end) || hurt(id)),
    )
}

/// One bound after another, against what was written above it: the walk begins at the same segment as the summary, so it
/// is no witness here.
fn above_bounds(
    ops: Vec<(Op, u8, Option<u8>)>,
    spans: (usize, Option<u32>),
) -> Result<(), TestCaseError> {
    let mut h = History::new();
    let mut lives = [Lives::new(h.w.reader()), Lives::walks(h.w.reader())];
    lives[0].r.caches.limit_spans(spans.0);
    lives[0].r.caches.shorten_blocks(spans.1);
    let wanted: Vec<_> = (0..4).map(all_of).collect();
    let mut at = 0;
    for (op, rise, fall) in ops {
        h = h.apply(op);
        at = fall.map_or(at + usize::from(rise), |f| at * usize::from(f) / 256);
        at = at.min(h.facts.len().saturating_sub(1));
        let Some(bound) = h.facts.get(at).map(|f| f.at) else {
            continue;
        };
        let within = Within {
            above: Some(bound),
            ..Within::default()
        };
        let (from, sound) = above_whole(&h, bound);
        for mut l in [Lives::new(h.w.reader()), Lives::walks(h.w.reader())] {
            let got = look(&h, &mut l, &wanted, within, None)?;
            prop_assert!(!sound || got.complete == [true; 4], "above {:?}", bound);
        }
        for l in &mut lives {
            let got = look(&h, l, &wanted, within, None)?;
            // A summary that begins lower still reads the damaged segments below the bound, and nothing says of a
            // segment gone above the one it begins at that it ended below the bound (Q-13724).
            let took = |of: &BTreeSet<u64>, from| l.took.range(from..).any(|id| of.contains(id));
            let held = took(&h.dropped, 0) || took(&h.removed, from);
            let sound = sound && h.damaged.is_empty() && !held;
            prop_assert!(!sound || got.complete == [true; 4], "above {:?}", bound);
        }
    }
    Ok(())
}

#[test]
fn a_release_above_a_bound_that_ends_with_a_segment_gone_leaves_a_new_reader_whole() {
    let write = |rise| (Op::Write(1, 1, 0), rise, None);
    let ops = vec![
        (Op::Seal, 156, None),
        write(81),
        (Op::Remove(13_037), 218, None),
        write(250),
        write(244),
        write(64),
        (Op::Seal, 22, None),
        (Op::Restore, 52, None),
        write(213),
        (Op::ReleaseOwn(1), 141, None),
    ];
    above_bounds(ops, (4 << 20, None)).unwrap();
}

proptest! {
    #[test]
    fn lookups_above_a_rising_bound_equal_the_log_read_whole(
        ops in prop::collection::vec((op(), any::<u8>(), prop::option::weighted(0.2, any::<u8>())), 1..16),
        spans in spans(),
    ) {
        above_bounds(ops, spans)?;
    }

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
