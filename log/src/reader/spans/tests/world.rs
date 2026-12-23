//! Random segments beside their summary, and the ranges and positions asked of it.

use proptest::sample::Index;

use super::*;

#[derive(Clone, Debug)]
pub(super) struct Segment {
    pub(super) generation: u32,
    pub(super) file_id: u64,
    pub(super) first: u64,
    pub(super) last: u64,
    base: i64,
    pub(super) records: Option<Vec<IndexRecord>>,
    /// What a later read of an opaque one gives.
    later: Vec<IndexRecord>,
    gone: bool,
}

impl Segment {
    fn sealed(&self) -> Sealed<'_> {
        Sealed {
            generation: self.generation,
            file_id: self.file_id,
            base_sequence: self.first,
            last_sequence: self.records.as_ref().map(|_| self.last),
            read: self.records.as_ref().map(|records| Read {
                first_commit_time: self.base,
                records,
            }),
        }
    }

    pub(super) fn at(&self, sequence: u64) -> Position {
        Position {
            generation: self.generation,
            sequence,
        }
    }

    /// Whether its slot must be opaque (Q-12826).
    pub(super) fn opaque(&self) -> bool {
        self.records
            .as_ref()
            .is_none_or(|r| r.iter().any(|r| r.min_t > r.max_t))
    }

    pub(super) fn of(&self, series_id: u32) -> impl Iterator<Item = &IndexRecord> {
        let records = self.records.iter().flatten();
        records.filter(move |r| r.series_id == series_id)
    }

    /// The walk's test of its index; a range that ends before it begins wants nothing (Q-12828).
    pub(super) fn meets(&self, w: &Wanted) -> bool {
        self.records.is_none()
            || self
                .of(w.series_id)
                .any(|r| w.from <= w.to && r.min_t <= w.to && w.from <= r.max_t)
    }
}

/// The summary beside the segments given to it.
#[derive(Debug)]
pub(super) struct World {
    pub(super) spans: SealedSpans,
    pub(super) segments: Vec<Segment>,
    pub(super) live_from: usize,
    full: bool,
}

impl World {
    pub(super) fn live(&self) -> impl Iterator<Item = (u32, &Segment)> {
        let all = self.segments.iter().enumerate().skip(self.live_from);
        all.filter(|(_, s)| !s.gone).map(|(k, s)| (k as u32, s))
    }

    /// The gaps between neighbours, in the order they are held.
    pub(super) fn holes(&self) -> Vec<Hole> {
        let live: Vec<&Segment> = self.live().map(|(_, s)| s).collect();
        let mut all: Vec<Hole> = live
            .windows(2)
            .filter(|w| w[0].generation == w[1].generation && w[0].records.is_some())
            .filter(|w| w[1].first > w[0].last + 1)
            .map(|w| Hole {
                generation: w[0].generation,
                prev: w[0].file_id,
                file_id: w[1].file_id,
                first: w[0].last + 1,
                last: w[1].first - 1,
            })
            .collect();
        let at = |h: &Hole| self.spans.holes().iter().position(|g| g == h);
        all.sort_by_key(at);
        all
    }

    /// The last sequence of the neighbour below `slot`, if it reads, and the base of the one above.
    fn ends(&self, slot: u32) -> (Option<u64>, Option<u64>) {
        let below = self.live().filter(|(k, _)| *k < slot).last();
        let above = self.live().find(|(k, _)| *k > slot);
        (
            below
                .filter(|(_, s)| s.records.is_some())
                .map(|(_, s)| s.last),
            above.map(|(_, s)| s.first),
        )
    }

    pub(super) fn opaque(&self) -> bool {
        self.live().any(|(_, s)| s.opaque())
    }

    fn check_bytes(&self) {
        assert_eq!(self.spans.bytes(), recount(&self.spans));
        assert!(self.full || self.spans.bytes() <= self.spans.cap);
        assert_eq!(self.spans.block_len % self.spans.run_len, 0);
    }
}

/// How far a segment's commit time is from the one before.
fn step() -> impl Strategy<Value = (i64, Option<i64>)> {
    prop_oneof![
        12 => (-1i64..=1).prop_map(|ns| (STEP + ns, None)),
        3 => (-7200i64..7200, -1i64..=1).prop_map(|(s, ns)| (s * SEC + ns, None)),
        2 => (-2 * SEC..2 * SEC).prop_map(|ns| (ns, None)),
        1 => (0i64..1_000).prop_map(|d| (0, Some(i64::MIN + d))),
        1 => (0i64..1_000).prop_map(|d| (0, Some(i64::MAX - d))),
        1 => (-1_000i64..1_000).prop_map(|d| (0, Some(d))),
    ]
}

/// An event time as an offset from its segment's commit time, or outright.
fn time() -> impl Strategy<Value = (i64, Option<i64>)> {
    let near = |days: i64| {
        (-600i64..600, -1i64..=1)
            .prop_map(move |(s, ns)| ((days * 86_400 + s) * SEC + ns, None::<i64>))
    };
    prop_oneof![
        12 => near(0),
        2 => near(-1),
        2 => near(-3),
        2 => near(30),
        1 => Just((0, Some(i64::MIN))),
        1 => Just((0, Some(i64::MAX))),
    ]
}

fn put((offset, outright): (i64, Option<i64>), base: i64) -> i64 {
    outright.unwrap_or(base.saturating_add(offset))
}

#[derive(Clone, Debug)]
enum Op {
    Push {
        gap: u64,
        restored: bool,
        sequence: u64,
        step: (i64, Option<i64>),
        records: Vec<IndexRecord>,
        reads: bool,
    },
    Release(Index, u64),
    Fill(Index),
    Forget(Index),
    HalveRuns,
    HalveBlocks,
}

fn op() -> impl Strategy<Value = Op> {
    let record = (0u32..30, time(), time(), 0u8..150, any::<bool>())
        .prop_map(|(series, a, b, inverted, many)| (series, a, b, inverted == 0, many));
    let push = (
        prop_oneof![6 => Just(0u64), 1 => 1u64..4],
        prop::bool::weighted(0.1),
        0u64..1_000,
        step(),
        prop::collection::vec(record, 0..12),
        prop::bool::weighted(0.9),
    )
        .prop_map(|(gap, restored, sequence, step, records, reads)| Op::Push {
            gap,
            restored,
            sequence,
            step,
            // Offsets for now: `world` puts them at the segment's commit time.
            records: records
                .into_iter()
                .map(|(series_id, a, b, inverted, many)| {
                    let (a, b) = (put(a, 0), put(b, 0));
                    let (min_t, max_t) = if inverted {
                        (a.max(b), a.min(b))
                    } else {
                        (a.min(b), a.max(b))
                    };
                    IndexRecord {
                        series_id,
                        fact_count: if many { u32::MAX / 2 } else { 1 },
                        min_t,
                        max_t,
                    }
                })
                .collect(),
            reads,
        });
    prop_oneof![
        16 => push,
        1 => (any::<Index>(), 0u64..2).prop_map(|(k, more)| Op::Release(k, more)),
        2 => any::<Index>().prop_map(Op::Fill),
        1 => any::<Index>().prop_map(Op::Forget),
        1 => Just(Op::HalveRuns),
        1 => Just(Op::HalveBlocks),
    ]
}

/// Plays `ops`, checking the bytes after each; stops when the summary is full.
fn play(ops: Vec<Op>, cap: usize, run_len: u32, block_len: u32) -> World {
    let mut w = World {
        spans: SealedSpans::sized(cap, run_len, block_len),
        segments: Vec::new(),
        live_from: 0,
        full: false,
    };
    for op in ops {
        match op {
            Op::Push {
                gap,
                restored,
                sequence,
                step,
                records,
                reads,
            } => {
                let before = w.segments.last();
                let base = put(step, before.map_or(1_700_000_000 * SEC, |s| s.base));
                let mut records = records;
                for r in &mut records {
                    // The ends stay where they are.
                    let place = |t: i64| match t {
                        i64::MIN | i64::MAX => t,
                        t => base.saturating_add(t),
                    };
                    (r.min_t, r.max_t) = (place(r.min_t), place(r.max_t));
                }
                records.sort_by_key(|r| r.series_id);
                let s = Segment {
                    generation: before.map_or(1, |s| s.generation) + u32::from(restored),
                    file_id: before.map_or(1, |s| s.file_id + 1) + gap,
                    first: sequence,
                    last: sequence + 9,
                    base,
                    records: reads.then(|| records.clone()),
                    later: records,
                    gone: false,
                };
                let pushed = w.spans.push(&s.sealed(), &mut |_| true);
                w.segments.push(s);
                w.full = pushed == Pushed::Full;
                assert_ne!(pushed, Pushed::Refused);
            }
            Op::Release(k, more) if !w.segments.is_empty() => {
                let id = w.segments[k.index(w.segments.len())].file_id + more;
                w.spans.release_below(id);
                let below = w.segments.iter().filter(|s| s.file_id < id).count();
                w.live_from = w.live_from.max(below);
            }
            Op::Fill(k) => {
                let opaque: Vec<u32> = w
                    .live()
                    .filter(|(_, s)| s.opaque())
                    .map(|(k, _)| k)
                    .collect();
                if !opaque.is_empty() {
                    let slot = *k.get(&opaque);
                    let s = &mut w.segments[slot as usize];
                    s.records.get_or_insert_with(|| s.later.clone());
                    let of = w.segments[slot as usize].sealed();
                    let ends = w.ends(slot);
                    w.full = w.spans.fill(slot, &of, ends, &mut |_| true) == Pushed::Full;
                }
            }
            Op::Forget(k) => {
                let live: Vec<u32> = w.live().map(|(k, _)| k).collect();
                if !live.is_empty() {
                    let slot = *k.get(&live);
                    let ends = w.ends(slot);
                    w.segments[slot as usize].gone = true;
                    w.full = w.spans.forget(slot, ends, &mut |_| true) == Pushed::Full;
                }
            }
            Op::Release(..) => {}
            Op::HalveRuns => _ = w.spans.halve_runs(),
            Op::HalveBlocks => _ = w.spans.halve_blocks(),
        }
        w.check_bytes();
        if w.full {
            break;
        }
    }
    w
}

pub(super) fn world() -> impl Strategy<Value = World> {
    (
        prop::collection::vec(op(), 1..70),
        prop_oneof![2 => Just(SPANS_BYTES), 1 => 1_500usize..12_000],
        1u32..=8,
        any::<Index>(),
    )
        .prop_map(|(ops, cap, run_len, k)| {
            let block_len = run_len * (1 + k.index((64 / run_len) as usize) as u32);
            play(ops, cap, run_len, block_len)
        })
}

/// A time at or beside an end of a record in the world, or anywhere.
#[derive(Clone, Debug)]
pub(super) struct Pick {
    segment: Index,
    record: Index,
    greatest: bool,
    aside: i64,
    outright: Option<i64>,
}

pub(super) fn pick() -> impl Strategy<Value = Pick> {
    (
        any::<Index>(),
        any::<Index>(),
        any::<bool>(),
        -1i64..=1,
        prop_oneof![
            8 => Just(None),
            1 => any::<i64>().prop_map(Some),
            1 => prop::sample::select(vec![i64::MIN, i64::MAX]).prop_map(Some),
        ],
    )
        .prop_map(|(segment, record, greatest, aside, outright)| Pick {
            segment,
            record,
            greatest,
            aside,
            outright,
        })
}

impl Pick {
    /// The time, and the series of the record it was taken from.
    pub(super) fn of(&self, w: &World) -> (i64, Option<u32>) {
        let r = (!w.segments.is_empty())
            .then(|| self.segment.get(&w.segments))
            .and_then(|s| s.records.as_ref())
            .filter(|r| !r.is_empty())
            .map(|r| self.record.get(r));
        let t = match (self.outright, r) {
            (Some(t), _) => t,
            (None, Some(r)) if self.greatest => r.max_t.saturating_add(self.aside),
            (None, Some(r)) => r.min_t.saturating_add(self.aside),
            (None, None) => self.aside,
        };
        (t, r.map(|r| r.series_id))
    }
}

pub(super) type Asked = (Option<u32>, Pick, Pick, bool);

pub(super) fn asked() -> impl Strategy<Value = Vec<Asked>> {
    let one = (
        prop::option::weighted(0.3, 0u32..32),
        pick(),
        pick(),
        prop::bool::weighted(0.05),
    );
    let few_or_many = prop_oneof![1usize..=4, 1usize..=24];
    (prop::collection::vec(one, 24), few_or_many).prop_map(|(mut all, n)| {
        all.truncate(n);
        all
    })
}

pub(super) fn wanted(w: &World, asked: &[Asked]) -> Vec<Wanted> {
    asked
        .iter()
        .map(|(series, from, to, inverted)| {
            let ((a, found), (b, _)) = (from.of(w), to.of(w));
            let series_id = series.or(found).unwrap_or(0);
            if *inverted {
                want(series_id, a.max(b), a.min(b))
            } else {
                want(series_id, a.min(b), a.max(b))
            }
        })
        .collect()
}

pub(super) type Cut = Option<(Index, bool, i64)>;

pub(super) fn cut() -> impl Strategy<Value = Cut> {
    prop::option::of((any::<Index>(), any::<bool>(), -1i64..=1))
}

/// A position at or beside an end of a segment, or of its block.
pub(super) fn position(w: &World, cut: &Cut) -> Option<Position> {
    let (k, last, aside) = cut.as_ref()?;
    let s = (!w.segments.is_empty()).then(|| k.get(&w.segments))?;
    Some(s.at((if *last { s.last } else { s.first }).saturating_add_signed(*aside)))
}

pub(super) fn is_subset(few: &[u32], more: &[u32]) -> bool {
    few.iter().all(|k| more.binary_search(k).is_ok())
}
