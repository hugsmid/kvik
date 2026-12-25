//! Readers of a sealed segment replaced, under its own name, by the same segment sealed without the batches it lost
//! (`kvik_log::reseal`): it may be shorter than the file they read before (`format.md` A.9).

mod swap_rig;

use std::collections::BTreeMap;

use kvik_log::FormatError;
use kvik_log::body::END_MARKER_LEN;
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::reader::{LogReader, ReadEvent, ReaderError, Wanted};
use kvik_log::scan::{ScanLimit, scan};
use proptest::prelude::*;
use swap_rig::*;

#[test]
fn a_pass_that_met_a_damaged_tail_under_the_mark_goes_on_after_the_segment_is_sealed_shorter() {
    let mut rig = Rig::new(false);
    let mut follower = reader(&rig.fs, 9);
    let mut taken = Facts::new();
    rig.commit_into(2, 2, 1);
    for _ in 0..12 {
        assert_eq!(rig.commit(2, 1).file_id, 2);
    }
    apply(&mut taken, &drain(&mut follower));
    let tail = batches(&rig.fs, 2).len();
    rig.commit(2, 1);
    damage(&rig.fs, 2, &batches(&rig.fs, 2)[tail..]);
    let met = drain(&mut follower);
    assert!(
        matches!(met[..], [ReadEvent::Corruption { file_id: 2, .. }]),
        "{met:?}"
    );
    // The mark leaves segment 2 with nothing after the damage in it.
    while rig.commit(2, 1).file_id == 2 {
        let b = batches(&rig.fs, 2);
        damage(&rig.fs, 2, &b[tail.min(b.len())..]);
    }
    rig.commit_into(4, 2, 1);
    let fs = rig.restart();
    let sealed = fs.read(&segment(2, true)).unwrap();
    let kept = batches(&fs, 2);
    assert_eq!(kept.len(), tail, "{} bytes", sealed.len());
    let events = drain(&mut follower);
    assert!(
        events.iter().all(|e| matches!(e, ReadEvent::Batch(_))),
        "the start recorded the loss"
    );
    apply(&mut taken, &events);
    assert_eq!(taken, read_all(&fs, 8));
}

/// Batches of segment 2, whose tail, from `kept` batches on, was damaged under the mark: `more` commits to follow it.
struct Shorter {
    fs: MemFs,
    follower: LogReader,
    taken: Facts,
    /// The mark's offset when the follower last read, the damaged batches below it met.
    reached: u64,
}

/// Segment 2 loses every batch after its first `kept`: `met` of them, of `n` facts each, while the follower reads
/// below the mark, the rest after its last refresh. The writer is stopped with the mark in segment 4 and, if `start`,
/// a start seals the segment shorter and records the loss; otherwise the segment is replaced by hand.
fn sealed_shorter(kept: usize, series: u32, met: usize, n: usize, start: bool) -> Shorter {
    let mut rig = Rig::new(false);
    let mut follower = reader(&rig.fs, 9);
    let mut taken = Facts::new();
    rig.commit_into(2, 6, series);
    while batches(&rig.fs, 2).len() < kept {
        assert_eq!(rig.commit(6, series).file_id, 2);
    }
    apply(&mut taken, &drain(&mut follower));
    for _ in 0..met {
        assert_eq!(rig.commit(n, 1).file_id, 2);
    }
    damage(&rig.fs, 2, &batches(&rig.fs, 2)[kept..]);
    let reached = mark(&rig.fs).offset;
    let events = drain(&mut follower);
    match (met, &events[..]) {
        (0, []) => {}
        (
            1..,
            [
                ReadEvent::Corruption {
                    file_id: 2, region, ..
                },
            ],
        ) => assert_eq!(region.end, reached),
        _ => panic!("{met} met: {events:?}"),
    }
    while rig.commit(6, 1).file_id < 4 {
        let b = batches(&rig.fs, 2);
        damage(&rig.fs, 2, &b[kept.min(b.len())..]);
    }
    let b = batches(&rig.fs, 2);
    damage(&rig.fs, 2, &b[kept.min(b.len())..]);
    let fs = if start {
        rig.restart()
    } else {
        let Rig { fs, w, .. } = rig;
        drop(w);
        swap(&fs, 2);
        fs
    };
    assert_eq!(batches(&fs, 2).len(), kept);
    Shorter {
        fs,
        follower,
        taken,
        reached,
    }
}

/// Where in the new file the point a follower reached in the old one falls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Falls {
    SealStart,
    Index,
    Trailer,
    EndMarker,
    PastEnd,
}

#[test]
fn a_resume_point_inside_the_new_seal_blocks_goes_on_without_a_false_region() {
    let mut met = BTreeMap::new();
    for (series, dropped, n) in [(1, 0, 1), (1, 1, 1), (1, 1, 8), (6, 2, 3)]
        .into_iter()
        .chain((1..=36).flat_map(|s| (1..=4).map(move |n| (s, 1, n))))
    {
        let mut s = sealed_shorter(8, series, dropped, n, true);
        let bytes = s.fs.read(&segment(2, true)).unwrap();
        let seal = scan(&bytes, &identity(2), ScanLimit::End)
            .unwrap()
            .seal
            .unwrap();
        let falls = match s.reached {
            at if at == seal.start => Falls::SealStart,
            at if at < seal.start => panic!("nothing dropped before {at}"),
            at if at < seal.trailer_offset => Falls::Index,
            at if at < seal.end - END_MARKER_LEN as u64 => Falls::Trailer,
            at if at < seal.end => Falls::EndMarker,
            _ => Falls::PastEnd,
        };
        *met.entry(falls).or_insert(0) += 1;
        let events = drain(&mut s.follower);
        assert!(
            events.iter().all(|e| matches!(e, ReadEvent::Batch(_))),
            "{falls:?}, {series} series, {dropped} dropped of {n}: {events:?}"
        );
        apply(&mut s.taken, &events);
        assert_eq!(s.taken, read_all(&s.fs, 8), "{falls:?}");
    }
    assert_eq!(met.len(), 5, "{met:?}");
}

#[test]
fn a_pass_past_the_end_of_an_unrecorded_shorter_segment_reports_the_hole() {
    let mut s = sealed_shorter(8, 1, 2, 6, false);
    let bytes = s.fs.read(&segment(2, true)).unwrap();
    assert!(s.reached > bytes.len() as u64);
    let last = batches(&s.fs, 2)[7].last;
    let next = batches(&s.fs, 3)[0].first;
    let holes = |events: &[ReadEvent]| -> Vec<_> {
        events
            .iter()
            .filter_map(|e| match e {
                ReadEvent::Hole {
                    file_id,
                    first,
                    last,
                } => Some((*file_id, first.sequence, last.sequence)),
                _ => None,
            })
            .collect()
    };
    let events = drain(&mut s.follower);
    assert_eq!(holes(&events), [(3, last + 1, next - 1)]);
    assert_eq!(
        holes(&drain(&mut reader(&s.fs, 8))),
        [(3, last + 1, next - 1)]
    );
    apply(&mut s.taken, &events);
    assert_eq!(s.taken, read_all(&s.fs, 7));
}

/// A segment still open that ends below the point read to: its lost end is given up to the file's end (Q-13337 (b)).
#[test]
fn a_pass_past_the_end_of_an_open_segment_cut_short_reports_its_end_once() {
    let mut rig = Rig::new(false);
    let mut follower = reader(&rig.fs, 9);
    rig.commit_into(2, 2, 1);
    for _ in 0..4 {
        assert_eq!(rig.commit(2, 1).file_id, 2);
    }
    let mut taken = Facts::new();
    apply(&mut taken, &drain(&mut follower));
    let end = batches(&rig.fs, 2).last().unwrap().end;
    rig.commit(2, 1);
    damage(&rig.fs, 2, &batches(&rig.fs, 2)[5..]);
    let reached = mark(&rig.fs);
    assert_eq!(reached.file_id, 2);
    assert!(matches!(
        drain(&mut follower)[..],
        [ReadEvent::Corruption { file_id: 2, .. }]
    ));
    rig.commit_into(3, 2, 1);
    let f = rig
        .fs
        .open(&segment(2, false), OpenMode::ReadWrite)
        .unwrap();
    f.set_len(end).unwrap();
    let events = drain(&mut follower);
    apply(&mut taken, &events);
    assert_eq!(taken, read_all(&rig.fs, 8));
    let next = batches(&rig.fs, 3)[0].first;
    let [
        ReadEvent::Corruption {
            file_id: 2,
            region,
            through,
            ..
        },
        rest @ ..,
    ] = &events[..]
    else {
        panic!("{events:?}");
    };
    assert_eq!(
        (region.start, region.end, *through),
        (reached.offset, reached.offset, Some(next - 1))
    );
    assert!(
        rest.iter().all(|e| matches!(e, ReadEvent::Batch(_))),
        "{rest:?}"
    );
    assert!(drain(&mut follower).is_empty());
}

/// A store whose segments below the mark's, 4, are sealed, and its facts.
fn sealed() -> (MemFs, Facts) {
    let mut rig = Rig::new(false);
    rig.commit_into(4, 4, 3);
    let fs = rig.restart();
    let facts = read_all(&fs, 90);
    (fs, facts)
}

#[test]
fn a_lookup_at_a_position_in_a_dropped_tail_answers_as_a_loss_before_and_after() {
    for shape in ["head", "middle", "tail", "three-batch tail"] {
        let (fs, whole) = sealed();
        let all = batches(&fs, 2);
        let n = all.len();
        let lost = match shape {
            "head" => 0..1,
            "middle" => n / 2..n / 2 + 1,
            "tail" => n - 1..n,
            _ => n - 3..n,
        };
        let (first, last) = (all[lost.start].first, all[lost.end - 1].last);
        let mut warm = reader(&fs, 1);
        assert_eq!(look(&mut warm, &fs, &whole)[1].0.len(), whole.len());
        damage(&fs, 2, &all[lost.clone()]);
        record(&fs, 2, &all[lost]);
        let shorter = shape.contains("tail");
        let before = seal_start(&fs, 2);
        let mut found = Vec::new();
        found.push(look(&mut warm, &fs, &whole));
        found.push(look(&mut reader(&fs, 2), &fs, &whole));
        assert_eq!((swap(&fs, 2).len() as u64) < before, shorter, "{shape}");
        found.push(look(&mut warm, &fs, &whole));
        found.push(look(&mut reader(&fs, 3), &fs, &whole));
        let want: Vec<u64> = whole
            .keys()
            .copied()
            .filter(|s| !(first..=last).contains(s))
            .collect();
        for (i, f) in found.iter().enumerate() {
            let [_, (facts, complete)] = f;
            let got: Vec<u64> = facts.iter().map(|f| f.position.sequence).collect();
            assert_eq!(got, want, "{shape} {i}");
            assert!(complete.iter().all(|&c| c), "{shape} {i}");
            assert_eq!(f, &found[0], "{shape} {i}");
        }
    }
}

#[test]
fn a_reader_that_kept_the_old_last_sequence_still_judges_the_gap_after_a_dropped_tail() {
    let (fs, _) = sealed();
    let all = batches(&fs, 2);
    let any = |series_id| Wanted {
        series_id,
        from: i64::MIN,
        to: i64::MAX,
    };
    // One the log does not hold, so that no segment is missed for a fact taken from it (Q-1066), and one of the segment
    // that goes: a reader that knows the segment misses it only for what it held (Q-12696).
    let (absent, held) = (any(1_000), any(1));
    let complete = |r: &mut LogReader, w| r.lookup(&[w], &|_, _, _| false).unwrap().complete[0];
    let mut warm = reader(&fs, 1);
    assert!(
        complete(&mut warm, absent),
        "it keeps segment 2's last sequence"
    );
    damage(&fs, 2, &all[all.len() - 2..]);
    record(&fs, 2, &all[all.len() - 2..]);
    swap(&fs, 2);
    let mut both = |what, w, want| {
        assert_eq!(complete(&mut warm, w), want, "kept: {what}");
        assert_eq!(complete(&mut reader(&fs, 2), w), want, "new: {what}");
    };
    both("the dropped tail is recorded", absent, true);
    let next = batches(&fs, 3);
    fs.remove_file(&segment(3, true)).unwrap();
    for w in [held, absent] {
        both("the next segment is gone", w, false);
    }
    record(&fs, 3, &next);
    for w in [held, absent] {
        both("and recorded", w, true);
    }
}

#[test]
fn a_reader_stopped_inside_a_segment_reads_again_a_whole_batch_between_two_lost_ones() {
    for swapped in [false, true] {
        let (fs, _) = sealed();
        let all = batches(&fs, 2);
        let mut follower = reader(&fs, 9);
        let mut taken = Facts::new();
        while !taken.contains_key(&all[3].last) {
            apply(&mut taken, &follower.refresh_some(1).unwrap().0.events);
        }
        damage(&fs, 2, &[all[1], all[3]]);
        record(&fs, 2, &[all[1], all[3]]);
        if swapped {
            swap(&fs, 2);
        }
        apply(&mut taken, &drain(&mut follower));
        assert!(taken.contains_key(&all[2].first), "{swapped}");
        assert_eq!(taken, read_all(&fs, 8), "{swapped}");
    }
}

#[test]
fn a_lookup_that_mapped_the_longer_file_finds_the_same_facts_from_inside_the_new_seal_blocks() {
    let mut rig = Rig::new(false);
    rig.commit_into(4, 1, 7);
    let fs = rig.restart();
    let whole = read_all(&fs, 90);
    let all = batches(&fs, 2);
    let tail = &all[all.len() - 1..];
    let mut warm = reader(&fs, 1);
    look(&mut warm, &fs, &whole);
    damage(&fs, 2, tail);
    record(&fs, 2, tail);
    look(&mut warm, &fs, &whole);
    let old_end = seal_start(&fs, 2);
    let len = swap(&fs, 2).len() as u64;
    assert!(seal_start(&fs, 2) < old_end && old_end < len);
    let new = look(&mut reader(&fs, 2), &fs, &whole);
    assert!(new.iter().all(|f| f.1.iter().all(|&c| c)));
    // Whether it calls the ranges complete is Q-13152.
    let facts = |f: Found| f.map(|f| f.0);
    assert_eq!(facts(look(&mut warm, &fs, &whole)), facts(new));
}

/// When the batches are damaged.
#[derive(Clone, Copy, Debug)]
enum When {
    /// The mark is in the segment, past this many batches more than two.
    Live(usize),
    /// The mark has left the segment.
    Passed,
    /// The segment is sealed and the writer gone.
    Sealed,
}

#[derive(Clone, Debug)]
struct Case {
    /// Facts per batch, by turn, over this many series.
    sizes: Vec<usize>,
    series: u32,
    /// The segment damaged, and how many follow it.
    target: u64,
    after: u64,
    /// Whether the running writer seals, or a start.
    seals: bool,
    when: When,
    /// The batches damaged, by index; `hit` always is and another, `hit + 1 + kept` round, never.
    mask: u32,
    hit: usize,
    kept: usize,
    /// The last batch is damaged, and each committed to the segment after it.
    goes_on: bool,
    /// The follower's refreshes by turn after a commit or a later step: none, a whole one (0) or one of so many items;
    /// from step `stop` on none until the segment is replaced.
    follow: Vec<Option<usize>>,
    stop: usize,
}

fn case() -> impl Strategy<Value = Case> {
    let when = prop_oneof![
        3 => (0..14usize).prop_map(When::Live),
        1 => Just(When::Passed),
        2 => Just(When::Sealed),
    ];
    let mask = prop_oneof![Just(0u32), any::<u32>(), (0..32u32).prop_map(|k| !0 << k)];
    let refresh =
        prop_oneof![2 => Just(None), 1 => Just(Some(0)), 2 => (1..40usize).prop_map(Some)];
    (
        (prop::collection::vec(1..=12usize, 1..6), 1..=8u32),
        (1..=3u64, 1..=2u64, any::<bool>()),
        (when, mask, any::<usize>(), any::<usize>(), any::<bool>()),
        (prop::collection::vec(refresh, 1..8), 0..200usize),
    )
        .prop_map(
            |(
                (sizes, series),
                (target, after, seals),
                (when, mask, hit, kept, goes_on),
                (follow, stop),
            )| {
                Case {
                    sizes,
                    series,
                    target,
                    after: after.max(3u64.saturating_sub(target)),
                    seals,
                    when,
                    mask,
                    hit,
                    kept,
                    goes_on,
                    follow,
                    stop,
                }
            },
        )
}

struct Follower {
    r: LogReader,
    facts: Facts,
    step: usize,
}

impl Follower {
    fn turn(&mut self, c: &Case) {
        self.step += 1;
        if self.step > c.stop {
            return;
        }
        match c.follow[self.step % c.follow.len()] {
            None => {}
            Some(0) => apply(&mut self.facts, &self.r.refresh().unwrap().events),
            Some(n) => apply(&mut self.facts, &self.r.refresh_some(n).unwrap().0.events),
        }
    }
}

fn seal_start(fs: &MemFs, file_id: u64) -> u64 {
    let bytes = fs.read(&segment(file_id, true)).unwrap();
    let seal = scan(&bytes, &identity(file_id), ScanLimit::End)
        .unwrap()
        .seal;
    seal.unwrap().start
}

/// Damages some of the target's batches and not all; those damaged.
fn hurt(fs: &MemFs, c: &Case) -> Vec<Batch> {
    let all = batches(fs, c.target);
    let n = all.len();
    let hit = if c.goes_on { n - 1 } else { c.hit % n };
    let kept = (hit + 1 + c.kept % (n - 1)) % n;
    let lost: Vec<Batch> = (0..n)
        .filter(|&i| i != kept && (i == hit || c.mask >> (i % 32) & 1 == 1))
        .map(|i| all[i])
        .collect();
    damage(fs, c.target, &lost);
    lost
}

fn swapped_reads_as_damaged(c: &Case) -> Result<(), TestCaseError> {
    let mut rig = Rig::new(c.seals);
    let mut follower = Follower {
        r: reader(&rig.fs, 1),
        facts: Facts::new(),
        step: 0,
    };
    let mut warm = reader(&rig.fs, 2);
    let mut mapped = 0;
    let mut whole = Facts::new();
    let mut lost = Vec::new();
    for k in 0.. {
        let at = rig.commit(c.sizes[k % c.sizes.len()], c.series).file_id;
        let due = match c.when {
            When::Live(n) => at > c.target || at == c.target && batches(&rig.fs, at).len() >= 2 + n,
            When::Passed => at > c.target,
            When::Sealed => false,
        };
        if due && lost.is_empty() {
            whole = read_all(&rig.fs, 3);
            look(&mut warm, &rig.fs, &whole);
            mapped = batches(&rig.fs, c.target).last().unwrap().end;
            lost = hurt(&rig.fs, c);
        } else if c.goes_on
            && let Some(&Batch { end, .. }) = lost.last()
        {
            let mut more = batches(&rig.fs, c.target);
            more.retain(|b| b.offset >= end);
            damage(&rig.fs, c.target, &more);
            lost.extend(more);
        }
        follower.turn(c);
        if at >= c.target + c.after {
            break;
        }
    }
    let fs = if c.seals {
        rig.seal();
        let Rig { fs, w, .. } = rig;
        drop(w);
        fs
    } else {
        rig.restart()
    };
    prop_assert!(fs.read(&segment(c.target, true)).is_some());
    follower.turn(c);
    if lost.is_empty() {
        whole = read_all(&fs, 3);
        look(&mut warm, &fs, &whole);
        lost = hurt(&fs, c);
        follower.turn(c);
    }
    let known = recorded(&fs);
    if known.is_empty() {
        record(&fs, c.target, &lost);
        follower.turn(c);
    }
    let known = recorded(&fs);
    prop_assert!(
        lost.iter()
            .all(|b| (b.first..=b.last).all(|s| is_lost(&known, s)))
    );
    let facts = read_all(&fs, 3);
    // Q-13152: such a lookup finds the same facts but may call a range incomplete.
    let inside_seal = |end: u64| {
        let len = fs.read(&segment(c.target, true)).unwrap().len() as u64;
        (seal_start(&fs, c.target) + 1..=len).contains(&end)
    };
    let complete = |f: &Found| f.iter().all(|f| f.1.iter().all(|&c| c));
    let facts_of = |f: &Found| f.clone().map(|f| f.0);
    let mut excused = inside_seal(mapped);
    let before = [&mut warm, &mut reader(&fs, 4)].map(|r| look(r, &fs, &whole));
    prop_assert_eq!(facts_of(&before[0]), facts_of(&before[1]));
    prop_assert!(complete(&before[1]) && (excused || complete(&before[0])));
    let old_end = seal_start(&fs, c.target);
    swap(&fs, c.target);
    excused |= inside_seal(old_end);
    prop_assert_eq!(&read_all(&fs, 3), &facts);
    let after = [&mut warm, &mut reader(&fs, 4)].map(|r| look(r, &fs, &whole));
    prop_assert_eq!(&after[1], &before[1]);
    prop_assert_eq!(facts_of(&after[0]), facts_of(&before[1]));
    prop_assert!(excused || complete(&after[0]));
    loop {
        let events = follower.r.refresh().unwrap().events;
        if events.is_empty() {
            break;
        }
        apply(&mut follower.facts, &events);
    }
    // A batch the follower took and no longer checks stays with it though it is lost now (Q-13146).
    follower.facts.retain(|&s, _| !is_lost(&known, s));
    prop_assert_eq!(&follower.facts, &facts);
    Ok(())
}

proptest! {
    #[test]
    fn readers_of_a_swapped_segment_read_what_they_read_of_the_damaged_one(c in case()) {
        swapped_reads_as_damaged(&c)?;
    }
}

#[test]
fn a_lookup_that_mapped_a_live_segment_finds_the_same_facts_once_a_start_seals_it_shorter() {
    swapped_reads_as_damaged(&Case {
        sizes: vec![1],
        series: 8,
        target: 1,
        after: 2,
        seals: false,
        when: When::Live(6),
        mask: !0 << 7,
        hit: 0,
        kept: 0,
        goes_on: true,
        follow: vec![None],
        stop: 0,
    })
    .unwrap();
}
