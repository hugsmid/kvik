use proptest::prelude::*;
use proptest::sample::Index;

use super::*;

const SEC: i64 = NANOS;
const STEP: i64 = 300 * SEC;

fn rec(series_id: u32, min_t: i64, max_t: i64) -> IndexRecord {
    IndexRecord {
        series_id,
        fact_count: 1,
        min_t,
        max_t,
    }
}

fn want(series_id: u32, from: i64, to: i64) -> Wanted {
    Wanted {
        series_id,
        from,
        to,
    }
}

fn pos(sequence: u64) -> Position {
    Position {
        generation: 1,
        sequence,
    }
}

/// Pushes segment `id` of generation 1, positions `10 * id` to `10 * id + 9`; opaque without `read`.
fn push(s: &mut SealedSpans, id: u64, read: Option<(i64, &[IndexRecord])>) -> Pushed {
    s.push(&Sealed {
        generation: 1,
        file_id: id,
        base_sequence: 10 * id,
        read: read.map(|(first_commit_time, records)| Read {
            last_sequence: 10 * id + 9,
            first_commit_time,
            records,
        }),
    })
}

fn take(s: &mut SealedSpans, id: u64, base: i64, records: &[IndexRecord]) {
    assert_eq!(push(s, id, Some((base, records))), Pushed::Taken);
}

fn chosen(s: &SealedSpans, series_id: u32, from: i64, to: i64) -> Vec<u32> {
    s.candidates(&[want(series_id, from, to)], None, None)
}

/// [`SealedSpans::bytes`] from the arrays themselves.
fn recount(s: &SealedSpans) -> usize {
    s.extents.capacity() * size_of::<Extent>()
        + s.bases.capacity() * size_of::<i64>()
        + s.blocks.capacity() * size_of::<Block>()
        + s.blocks
            .iter()
            .map(|b| size_of_val(&*b.series))
            .sum::<usize>()
        + s.opaque.len() * OPAQUE_BYTES
}

#[derive(Clone, Debug)]
struct Segment {
    generation: u32,
    file_id: u64,
    first: u64,
    last: u64,
    base: i64,
    records: Option<Vec<IndexRecord>>,
}

impl Segment {
    fn sealed(&self) -> Sealed<'_> {
        Sealed {
            generation: self.generation,
            file_id: self.file_id,
            base_sequence: self.first,
            read: self.records.as_ref().map(|records| Read {
                last_sequence: self.last,
                first_commit_time: self.base,
                records,
            }),
        }
    }

    fn at(&self, sequence: u64) -> Position {
        Position {
            generation: self.generation,
            sequence,
        }
    }

    /// Whether its slot must be opaque (Q-12826).
    fn opaque(&self) -> bool {
        self.records
            .as_ref()
            .is_none_or(|r| r.iter().any(|r| r.min_t > r.max_t))
    }

    fn of(&self, series_id: u32) -> impl Iterator<Item = &IndexRecord> {
        let records = self.records.iter().flatten();
        records.filter(move |r| r.series_id == series_id)
    }

    /// The walk's test of its index; a range that ends before it begins wants nothing (Q-12828).
    fn meets(&self, w: &Wanted) -> bool {
        self.records.is_none()
            || self
                .of(w.series_id)
                .any(|r| w.from <= w.to && r.min_t <= w.to && w.from <= r.max_t)
    }
}

/// The summary beside the segments given to it.
#[derive(Debug)]
struct World {
    spans: SealedSpans,
    segments: Vec<Segment>,
    live_from: usize,
    full: bool,
}

impl World {
    fn live(&self) -> impl Iterator<Item = (u32, &Segment)> {
        let all = self.segments.iter().enumerate().skip(self.live_from);
        all.map(|(k, s)| (k as u32, s))
    }

    fn opaque(&self) -> bool {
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
        records: Option<Vec<IndexRecord>>,
    },
    Release(Index, u64),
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
        prop::option::weighted(0.95, prop::collection::vec(record, 0..12)),
    )
        .prop_map(|(gap, restored, sequence, step, records)| Op::Push {
            gap,
            restored,
            sequence,
            step,
            // Offsets for now: `world` puts them at the segment's commit time.
            records: records.map(|r| {
                r.into_iter()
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
                    .collect()
            }),
        });
    prop_oneof![
        16 => push,
        1 => (any::<Index>(), 0u64..2).prop_map(|(k, more)| Op::Release(k, more)),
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
            } => {
                let before = w.segments.last();
                let base = put(step, before.map_or(1_700_000_000 * SEC, |s| s.base));
                let mut records = records;
                for r in records.iter_mut().flatten() {
                    // The ends stay where they are.
                    let place = |t: i64| match t {
                        i64::MIN | i64::MAX => t,
                        t => base.saturating_add(t),
                    };
                    (r.min_t, r.max_t) = (place(r.min_t), place(r.max_t));
                }
                if let Some(r) = &mut records {
                    r.sort_by_key(|r| r.series_id);
                }
                let s = Segment {
                    generation: before.map_or(1, |s| s.generation) + u32::from(restored),
                    file_id: before.map_or(1, |s| s.file_id + 1) + gap,
                    first: sequence,
                    last: sequence + 9,
                    base,
                    records,
                };
                let pushed = w.spans.push(&s.sealed());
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

fn world() -> impl Strategy<Value = World> {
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
struct Pick {
    segment: Index,
    record: Index,
    greatest: bool,
    aside: i64,
    outright: Option<i64>,
}

fn pick() -> impl Strategy<Value = Pick> {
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
    fn of(&self, w: &World) -> (i64, Option<u32>) {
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

type Asked = (Option<u32>, Pick, Pick, bool);

fn asked() -> impl Strategy<Value = Vec<Asked>> {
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

fn wanted(w: &World, asked: &[Asked]) -> Vec<Wanted> {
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

type Cut = Option<(Index, bool, i64)>;

fn cut() -> impl Strategy<Value = Cut> {
    prop::option::of((any::<Index>(), any::<bool>(), -1i64..=1))
}

/// A position at or beside an end of a segment, or of its block.
fn position(w: &World, cut: &Cut) -> Option<Position> {
    let (k, last, aside) = cut.as_ref()?;
    let s = (!w.segments.is_empty()).then(|| k.get(&w.segments))?;
    Some(s.at((if *last { s.last } else { s.first }).saturating_add_signed(*aside)))
}

fn is_subset(few: &[u32], more: &[u32]) -> bool {
    few.iter().all(|k| more.binary_search(k).is_ok())
}

proptest! {
    #[test]
    fn the_slots_chosen_include_every_segment_whose_index_meets_the_range(
        w in world(),
        asked in asked(),
        above in cut(),
        upto in cut(),
    ) {
        let wanted = wanted(&w, &asked);
        let (above, upto) = (position(&w, &above), position(&w, &upto));
        let got = w.spans.candidates(&wanted, above, upto);
        prop_assert!(got.is_sorted_by(|a, b| a < b), "{:?}", got);
        prop_assert!(got.iter().all(|k| (w.live_from..w.segments.len()).contains(&(*k as usize))));
        for (k, s) in w.live() {
            let inside = above.is_none_or(|p| s.at(s.last) > p) && upto.is_none_or(|p| s.at(s.first) <= p);
            let needed = s.opaque() || (inside && wanted.iter().any(|w| s.meets(w)));
            prop_assert!(!needed || got.binary_search(&k).is_ok(), "slot {} of {:?}", k, got);
            let name = w.spans.name(k).unwrap();
            prop_assert_eq!((name.generation, name.file_id), (s.generation, s.file_id));
        }
        let mut each: Vec<u32> = wanted.iter().flat_map(|one| w.spans.candidates(&[*one], above, upto)).collect();
        each.sort_unstable();
        each.dedup();
        prop_assert_eq!(got, each);
    }

    #[test]
    fn coarsening_only_adds_candidates(
        w in world(),
        asked in asked(),
        above in cut(),
        upto in cut(),
        halvings in prop::collection::vec(any::<bool>(), 1..8),
    ) {
        let mut w = w;
        let wanted = wanted(&w, &asked);
        let (above, upto) = (position(&w, &above), position(&w, &upto));
        let mut before = w.spans.candidates(&wanted, above, upto);
        for runs in halvings {
            let halved = if runs { w.spans.halve_runs() } else { w.spans.halve_blocks() };
            let after = w.spans.candidates(&wanted, above, upto);
            prop_assert!(is_subset(&before, &after), "{:?} then {:?}", before, after);
            prop_assert!(halved || before == after);
            prop_assert_eq!(w.spans.bytes(), recount(&w.spans));
            before = after;
        }
    }

    #[test]
    fn reach_before_never_understates_the_last_reach(
        w in world(),
        series in prop::option::weighted(0.3, 0u32..32),
        to in pick(),
        upto in cut(),
    ) {
        let (to, found) = to.of(&w);
        let series = series.or(found).unwrap_or(0);
        let upto = position(&w, &upto);
        let walk = w
            .live()
            .filter(|(_, s)| upto.is_none_or(|p| s.at(s.first) <= p))
            .flat_map(|(_, s)| s.of(series))
            .filter(|r| r.min_t <= to)
            .map(|r| r.max_t.min(to))
            .max();
        let got = w.spans.reach_before(series, to, upto);
        prop_assert_eq!(got == Reach::Unknown, w.opaque());
        match got {
            Reach::Unknown => {}
            Reach::Nothing => prop_assert_eq!(walk, None),
            Reach::AtMost(t) => prop_assert!(t <= to && walk.is_none_or(|w| w <= t)),
        }
    }
}

#[test]
fn a_day_late_series_chooses_as_many_segments_as_one_on_time() {
    let day = 86_400 * SEC;
    let mut s = SealedSpans::sized(SPANS_BYTES, 1, 512);
    for k in 0..20_000 {
        let base = k * STEP;
        let on_time = rec(1, base - STEP, base - SEC);
        let late = rec(2, base - day - STEP, base - day - SEC);
        take(&mut s, k as u64 + 1, base, &[on_time, late]);
    }
    assert_eq!((s.run_len, s.block_len), (1, 512));
    let from = 10_000 * STEP;
    let to = from + 3_599 * SEC;
    assert_eq!(chosen(&s, 1, from, to), Vec::from_iter(10_001..10_013));
    assert_eq!(
        chosen(&s, 2, from, to),
        Vec::from_iter(10_001 + 288..10_013 + 288)
    );
}

#[test]
fn a_saturated_offset_is_unbounded() {
    let far = (i64::from(i32::MAX) + 10) * SEC;
    let base = 5_000_000_000 * SEC;
    // At the push: the offsets do not fit, and the segment is chosen at the far end of its record.
    let mut s = SealedSpans::sized(SPANS_BYTES, 1, 4);
    take(
        &mut s,
        1,
        base,
        &[rec(1, base - far, base), rec(2, base, base + far)],
    );
    assert_eq!(s.blocks[0].series[0].early, i32::MIN);
    assert_eq!(s.blocks[0].series[1].late, i32::MAX);
    assert_eq!(chosen(&s, 1, base - far, base - far), [0]);
    assert_eq!(chosen(&s, 2, base + far, base + far), [0]);
    // Offsets beyond the other ends are finite, and still choose the segment.
    let mut s = SealedSpans::sized(SPANS_BYTES, 1, 4);
    let (after, before) = (base + far, base - far);
    take(
        &mut s,
        1,
        base,
        &[rec(1, after, after), rec(2, before, before)],
    );
    assert_eq!(s.blocks[0].series[0].early, i32::MAX);
    assert_eq!(s.blocks[0].series[1].late, i32::MIN);
    assert_eq!(chosen(&s, 1, after, after), [0]);
    assert_eq!(chosen(&s, 2, before, before), [0]);
    // At a merge of runs: each offset fits, their sum does not.
    let near = 1_500_000_000 * SEC;
    for (second, series) in [(base - near, 1), (base + near, 2)] {
        let mut s = SealedSpans::sized(SPANS_BYTES, 1, 4);
        take(&mut s, 1, base, &[]);
        let records = [rec(1, second - near, second), rec(2, second, second + near)];
        take(&mut s, 2, second, &records);
        assert!(s.halve_runs());
        let of = s.blocks[0].series[series as usize - 1];
        let (end, t) = match series {
            1 => (of.early == i32::MIN, second - near),
            _ => (of.late == i32::MAX, second + near),
        };
        assert!(end, "{of:?}");
        assert_eq!(chosen(&s, series, t, t), [0, 1]);
    }
}

#[test]
fn times_at_the_ends_of_the_clock_do_not_wrap() {
    let (least, greatest) = (i64::MIN, i64::MAX);
    for (base, r) in [
        (least, rec(1, least, least + 3 * SEC)),
        (greatest, rec(1, greatest - 3 * SEC, greatest)),
        (greatest, rec(1, least, least)),
        (least, rec(1, greatest, greatest)),
    ] {
        let mut s = SealedSpans::new();
        take(&mut s, 1, base, &[r]);
        assert_eq!(chosen(&s, 1, r.min_t, r.min_t), [0], "{base} {r:?}");
        assert_eq!(chosen(&s, 1, r.max_t, r.max_t), [0], "{base} {r:?}");
    }
}

#[test]
fn offsets_round_outward_at_push_and_at_a_run_merge() {
    let offsets = |s: &SealedSpans| {
        let of = s.blocks[0].series[0];
        (of.early, of.late)
    };
    let base = 1_000 * SEC;
    for (min, max, want) in [
        (-1, 1, (-1, 1)),
        (1, SEC + 1, (0, 2)),
        (-SEC - 1, -1, (-2, 0)),
        (-SEC, SEC, (-1, 1)),
    ] {
        let mut s = SealedSpans::sized(SPANS_BYTES, 1, 4);
        take(&mut s, 1, base, &[rec(1, base + min, base + max)]);
        assert_eq!(offsets(&s), want, "{min} {max}");
        assert_eq!(chosen(&s, 1, base + min, base + min), [0]);
        assert_eq!(chosen(&s, 1, base + max, base + max), [0]);
    }
    for (apart, want) in [
        (1, (0, 1)),
        (-1, (-1, 0)),
        (SEC + 1, (0, 2)),
        (-SEC - 1, (-2, 0)),
    ] {
        let mut s = SealedSpans::sized(SPANS_BYTES, 1, 4);
        let second = base + apart;
        take(&mut s, 1, base, &[]);
        take(&mut s, 2, second, &[rec(1, second, second)]);
        assert!(s.halve_runs());
        assert_eq!(offsets(&s), want, "{apart}");
        assert_eq!(chosen(&s, 1, second, second), [0, 1]);
    }
}

#[test]
fn a_slot_joining_a_merged_run_is_measured_from_the_runs_base() {
    let mut s = SealedSpans::sized(SPANS_BYTES, 4, 4);
    take(&mut s, 1, 0, &[rec(1, 0, 0)]);
    take(&mut s, 2, 900 * SEC, &[rec(1, 900 * SEC, 900 * SEC)]);
    assert_eq!(s.bases, [0]);
    assert_eq!(
        (s.blocks[0].series[0].early, s.blocks[0].series[0].late),
        (0, 900)
    );
    assert_eq!(chosen(&s, 1, 900 * SEC, 900 * SEC), [0, 1]);
}

#[test]
fn the_first_known_commit_time_dates_the_segments_before_it() {
    let base = 1_700_000_000 * SEC;
    let mut s = SealedSpans::sized(SPANS_BYTES, 1, 4);
    assert_eq!(push(&mut s, 1, None), Pushed::Taken);
    assert_eq!(push(&mut s, 2, None), Pushed::Taken);
    take(&mut s, 3, base, &[rec(1, base, base)]);
    assert_eq!(push(&mut s, 4, None), Pushed::Taken);
    assert_eq!(s.bases, [base; 4]);
    assert!(s.halve_runs());
    let of = s.blocks[0].series[0];
    assert_eq!((of.early, of.late), (0, 0));
}

#[test]
fn an_inverted_record_makes_its_segment_always_chosen() {
    let mut s = SealedSpans::new();
    take(&mut s, 1, 0, &[rec(1, 10, 5)]);
    take(&mut s, 2, 0, &[rec(1, 5, 10)]);
    // The walk's own test matches the inverted record for this range.
    assert_eq!(chosen(&s, 1, 0, 20), [0, 1]);
    assert_eq!(chosen(&s, 2, 700, 800), [0]);
    assert_eq!(s.reach_before(1, 20, None), Reach::Unknown);
}

#[test]
fn a_range_that_ends_before_it_begins_chooses_only_the_opaque_segments() {
    let mut s = SealedSpans::new();
    take(&mut s, 1, 0, &[rec(1, 0, 10)]);
    assert_eq!(push(&mut s, 2, None), Pushed::Taken);
    assert_eq!(chosen(&s, 1, 10, 9), [1]);
}

#[test]
fn records_out_of_order_make_their_segment_always_chosen() {
    let mut s = SealedSpans::new();
    take(&mut s, 1, 0, &[rec(2, 0, 1), rec(1, 0, 1)]);
    assert_eq!(chosen(&s, 7, 50, 60), [0]);
}

#[test]
fn an_opaque_segment_is_chosen_for_every_range_until_released() {
    let mut s = SealedSpans::sized(SPANS_BYTES, 1, 2);
    take(&mut s, 1, 0, &[rec(1, 0, 10)]);
    assert_eq!(push(&mut s, 2, None), Pushed::Taken);
    take(&mut s, 3, 0, &[rec(1, 20, 30)]);
    assert_eq!(chosen(&s, 1, 100, 200), [1]);
    assert_eq!(chosen(&s, 1, 5, 4), [1]);
    assert_eq!(s.candidates(&[], Some(pos(1_000)), None), [1]);
    assert_eq!(s.candidates(&[], None, Some(pos(1))), [1]);
    assert_eq!(s.reach_before(1, 50, None), Reach::Unknown);
    s.release_below(2);
    assert_eq!(chosen(&s, 1, 0, 200), [1, 2]);
    s.release_below(3);
    assert_eq!(chosen(&s, 1, 0, 200), [2]);
    assert_eq!(s.reach_before(1, 50, None), Reach::AtMost(30));
    assert_eq!(s.reach_before(1, 25, None), Reach::AtMost(25));
    assert_eq!(s.reach_before(1, 19, None), Reach::Nothing);
    assert_eq!(s.reach_before(1, 50, Some(pos(29))), Reach::Nothing);
    assert!(s.blocks[0].series.is_empty());
    s.release_below(1);
    assert_eq!((s.live_from, chosen(&s, 1, 0, 200)), (2, vec![2]));
}

#[test]
fn a_block_outside_the_positions_wanted_is_passed_over() {
    let mut s = SealedSpans::sized(SPANS_BYTES, 1, 2);
    for id in 1..=4 {
        take(&mut s, id, 0, &[rec(1, 0, 10)]);
    }
    let at = |above, upto| s.candidates(&[want(1, 0, 10)], above, upto);
    assert_eq!(at(None, None), [0, 1, 2, 3]);
    assert_eq!(at(Some(pos(29)), None), [2, 3]);
    assert_eq!(at(Some(pos(28)), None), [0, 1, 2, 3]);
    assert_eq!(at(None, Some(pos(29))), [0, 1]);
    assert_eq!(at(None, Some(pos(30))), [0, 1, 2, 3]);
}

#[test]
fn file_ids_ascend_and_a_gap_or_a_generation_keeps_every_name() {
    let mut s = SealedSpans::new();
    let given = [(1, 3), (1, 4), (1, 9), (2, 10), (2, 11)];
    for (generation, file_id) in given {
        let sealed = Sealed {
            generation,
            file_id,
            base_sequence: 0,
            read: None,
        };
        assert_eq!(s.push(&sealed), Pushed::Taken);
        assert_eq!(s.push(&sealed), Pushed::Refused);
    }
    assert_eq!((s.extents.len(), s.slots()), (3, 5));
    for (slot, (generation, file_id)) in given.into_iter().enumerate() {
        let name = SegmentName {
            generation,
            file_id,
            sealed: true,
        };
        assert_eq!(s.name(slot as u32), Some(name));
    }
    assert_eq!(s.name(5), None);
    s.release_below(8);
    assert_eq!(s.live_from, 2);
    s.release_below(100);
    assert_eq!(s.live_from, 5);
}

#[test]
fn facts_saturate_and_the_share_of_a_range_sums_over_the_blocks() {
    let many = |min_t, max_t| IndexRecord {
        fact_count: u32::MAX - 1,
        ..rec(1, min_t, max_t)
    };
    let mut s = SealedSpans::sized(SPANS_BYTES, 1, 2);
    take(&mut s, 1, 0, &[many(0, 99)]);
    take(&mut s, 2, 0, &[many(0, 99)]);
    assert_eq!(s.blocks[0].series[0].facts, u32::MAX);
    let ten = IndexRecord {
        fact_count: 10,
        ..rec(1, 100, 199)
    };
    take(&mut s, 3, 0, &[ten]);
    assert_eq!(s.share(&want(1, 100, 149)), 5.0);
    assert_eq!(s.share(&want(1, 0, 149)), f64::from(u32::MAX) + 5.0);
    assert_eq!(s.share(&want(2, 0, 149)), 0.0);
    assert!(s.halve_blocks());
    assert_eq!(s.blocks[0].series[0].facts, u32::MAX);
}

#[test]
fn more_than_sixteen_wanted_series_choose_what_a_search_for_each_chooses() {
    let mut s = SealedSpans::sized(SPANS_BYTES, 1, 8);
    for k in 0..200u32 {
        let base = i64::from(k) * STEP;
        let records: Vec<_> = (0..40)
            .filter(|id| (id + k) % 3 == 0)
            .map(|id| rec(id, base, base + i64::from(id)))
            .collect();
        take(&mut s, u64::from(k) + 1, base, &records);
    }
    let wanted: Vec<Wanted> = (0..24u32)
        .rev()
        .map(|k| {
            let from = i64::from(k) * 7 * STEP;
            // Every third one wants a series twice.
            want(k - k % 3 / 2, from, from + STEP)
        })
        .collect();
    let mut each: Vec<u32> = wanted
        .iter()
        .flat_map(|w| s.candidates(&[*w], None, None))
        .collect();
    each.sort_unstable();
    each.dedup();
    assert!(!each.is_empty() && each.len() < 200);
    assert_eq!(s.candidates(&wanted, None, None), each);
}

#[test]
fn a_summary_that_cannot_be_halved_further_is_given_up() {
    let of = |n: u32| Vec::from_iter((0..n).map(|id| rec(id, 0, 1)));
    let mut s = SealedSpans::new();
    take(&mut s, 1, 0, &of(131_000));
    take(&mut s, 2, 0, &of(131_000));
    assert_eq!(push(&mut s, 3, Some((0, &of(132_000)))), Pushed::Full);
    assert_eq!(s.bases.len(), 1);
}

#[test]
fn a_series_span_takes_32_bytes() {
    assert_eq!(size_of::<SeriesSpan>(), 32);
}

#[test]
fn the_summary_of_a_million_segments_stays_within_its_bytes() {
    for (segments, series) in [(105_120u64, 400u32), (105_120, 2_000), (1_000_000, 400)] {
        let began = std::time::Instant::now();
        let mut s = SealedSpans::new();
        let mut records: Vec<_> = (0..series).map(|id| rec(id, 0, 0)).collect();
        for k in 0..segments {
            let base = k as i64 * STEP;
            for r in &mut records {
                (r.min_t, r.max_t) = (base - STEP, base - 1);
            }
            take(&mut s, k + 1, base, &records);
            assert!(s.bytes() <= SPANS_BYTES);
        }
        assert_eq!(s.bytes(), recount(&s));
        println!(
            "{segments} x {series}: run {}, block {}, {} bytes, {:?}",
            s.run_len,
            s.block_len,
            s.bytes(),
            began.elapsed()
        );
        let from = (segments as i64 / 2) * STEP;
        let hour = chosen(&s, 7, from, from + 3_600 * SEC - 1);
        assert!((12..=12 + 2 * s.run_len as usize).contains(&hour.len()));
    }
}
