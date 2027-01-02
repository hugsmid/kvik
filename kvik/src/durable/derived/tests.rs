use std::ops::Bound;
use std::time::Duration;

use kvik_log::content::BatchContent;
use kvik_log::directory::series::CandidateValue;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value, ValueType as LogType};
use kvik_log::reader::ReadEvent;
use proptest::prelude::*;

use super::*;
use crate::durable::index::{Index, Stored};
use crate::durable::registry::definition_of;
use crate::series::{ChangedAtKind, Kind, SeriesSpec, ValueType};

const S: i64 = 1_000_000_000;
const T0: i64 = 1_767_225_600 * S;

fn at(sequence: u64) -> LogPos {
    LogPos {
        generation: 0,
        sequence,
    }
}

/// Series 1 to 3 defined, 3 versioned; series 4 has facts and no definition (orphans).
fn definitions() -> Vec<Item> {
    let gauge = SeriesSpec::new(
        "a/b/c",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    );
    let versioned = gauge.clone().versioned(ChangedAtKind::Version);
    [(1, gauge.clone()), (2, gauge), (3, versioned)]
        .into_iter()
        .map(|(id, spec)| {
            let d = definition_of(&spec, id, Duration::from_secs(300)).unwrap();
            Item::Entry(Box::new(Entry::Definition(Box::new(d))))
        })
        .collect()
}

#[derive(Clone, Debug)]
struct Gen {
    series: u32,
    dt: i64,
    quality: u8,
    absent: bool,
    future: bool,
    changed_at: u64,
    unsynced: bool,
    kind: u8,
}

fn gen_fact() -> impl Strategy<Value = Gen> {
    (
        (1u32..=4, -30i64..30, 0u8..6),
        (any::<bool>(), any::<bool>(), 0u64..4, any::<bool>(), 0u8..5),
    )
        .prop_map(
            |((series, dt, quality), (absent, future, changed_at, unsynced, kind))| Gen {
                series,
                dt,
                quality,
                absent: absent && quality == 0,
                future,
                changed_at,
                unsynced,
                kind,
            },
        )
}

/// Batches one second apart, each `received_at` its second; event times within half a minute either side, so some
/// facts are ahead of the write time.
fn history(batches: &[Vec<Gen>]) -> Vec<ReadBatch> {
    let mut out = Vec::new();
    let mut seq = 1u64;
    let mut push = |items: Vec<Item>, k: i64| {
        let n: u64 = items.iter().map(Item::sequences).sum();
        out.push(ReadBatch {
            file_id: 1,
            offset: 0,
            first: at(seq),
            last: at(seq + n - 1),
            commit_time: T0 + k * S,
            content: BatchContent {
                first_sequence: seq,
                received_at: T0 + k * S,
                items,
            },
        });
        seq += n;
    };
    push(definitions(), 0);
    for (k, b) in batches.iter().enumerate() {
        let k = k as i64 + 1;
        let items = b
            .iter()
            .map(|g| {
                let quality = match g.quality {
                    0 => Quality::Bad,
                    1 => Quality::Suspect,
                    _ => Quality::Good,
                };
                Item::Fact(FactRow {
                    series_id: g.series,
                    t: T0 + (k + g.dt) * S,
                    quality,
                    flags: FactFlags {
                        future: g.future,
                        unsynced_clock: g.unsynced,
                        ..FactFlags::default()
                    },
                    value: if g.absent {
                        Value::Absent {
                            value_type: LogType::F64,
                            scale: 0,
                        }
                    } else {
                        let v = (k as u64) << 8 | u64::from(g.series);
                        match g.kind {
                            0 => Value::F64(v),
                            1 => Value::Decimal {
                                units: -(v as i64),
                                scale: (k % 19) as u8,
                            },
                            2 => Value::State(v as u16),
                            3 => Value::Bool(k % 2 == 0),
                            _ => Value::Text(format!("t{v}")),
                        }
                    },
                    changed_at: (g.series == 3).then_some(g.changed_at),
                })
            })
            .collect::<Vec<_>>();
        if !items.is_empty() {
            push(items, k);
        }
    }
    out
}

fn index_of(h: &[ReadBatch], through: LogPos) -> Index {
    let mut i = Index::default();
    let events: Vec<_> = h
        .iter()
        .filter(|b| b.last <= through)
        .cloned()
        .map(ReadEvent::Batch)
        .collect();
    i.apply(&events, through);
    i
}

fn bad(s: &Stored) -> bool {
    s.row.quality == Quality::Bad || s.no_value()
}

/// Checks a fold's entries against the full index of the same batches; returns how many candidates were sure.
fn check(entries: &[SeriesEntry], index: &Index, written_at: i64) -> usize {
    let mut sure = 0;
    for id in 1..=4u32 {
        let e = entries.iter().find(|e| e.series_id == id);
        let facts = index.series_facts(id).count() as u64;
        assert_eq!(e.map_or(0, |e| e.fact_count), facts, "series {id}");
        if facts == 0 {
            continue;
        }
        let e = e.unwrap();
        assert_eq!(e.latest_t, index.latest_t(id), "series {id}");
        assert_eq!(
            e.lateness_reference,
            index.lateness_reference(id),
            "series {id}"
        );
        let defined = index.registry().get(id).is_some();
        assert_eq!(
            e.orphan_count,
            if defined { 0 } else { facts },
            "series {id}"
        );
        sure += usize::from(check_live(e, index, written_at));
    }
    sure
}

fn entries_of(b: &ReadBatch) -> Vec<(LogPos, &Entry)> {
    let mut sequence = b.first.sequence;
    let mut out = Vec::new();
    for i in &b.content.items {
        if let Item::Entry(e) = i {
            out.push((at(sequence), &**e));
        }
        sequence += i.sequences();
    }
    out
}

/// The state a start from the log gives series `id` for its released facts.
fn state_below(released: &Index, kept: &Index, id: u32, now: i64) -> State {
    let max_t = released.latest_t(id);
    if kept.latest_t(id) > max_t && kept.lateness_reference(id) > max_t {
        let mut st = State::default();
        st.unread_to(max_t.unwrap(), now);
        return st;
    }
    let mut ts: Vec<i64> = released.series_facts(id).map(|s| s.row.t).collect();
    ts.sort_unstable();
    let mut st = State::default();
    for from in ts.into_iter().rev() {
        let mut rows: Vec<Stored> = released
            .series_facts(id)
            .filter(|s| s.row.t >= from)
            .cloned()
            .collect();
        rows.sort_by_key(|r| r.position);
        st = State::of_released(&rows, id == 3);
        if st.latest().1.is_some() && st.promoted(now, id == 3).0.is_some() {
            break;
        }
    }
    st
}

/// Checks the live candidate and the next pending fact of `e` where it says them; whether the candidate was sure.
fn check_live(e: &SeriesEntry, index: &Index, written_at: i64) -> bool {
    let id = e.series_id;
    let versioned = id == 3;
    if !e.candidate_unsure {
        let expected = index
            .current_between(
                id,
                versioned,
                Bound::Unbounded,
                Bound::Included(written_at),
                true,
            )
            .find(|s| !bad(s))
            .map(|s| (s.row.t, s.position));
        assert_eq!(
            e.candidate.map(|c| (c.t, c.position)),
            expected,
            "series {id}"
        );
        // Value and quality as the fact holds them, unless the entry says to read them at the position.
        if let Some(c) = e
            .candidate
            .filter(|c| c.value != CandidateValue::AtPosition)
        {
            let f = index
                .series_facts(id)
                .find(|s| s.position == c.position)
                .unwrap();
            let expected = match &f.row.value {
                Value::F64(b) => CandidateValue::F64(*b),
                Value::Decimal { units, scale } => CandidateValue::Decimal {
                    units: *units,
                    scale: *scale,
                },
                Value::State(x) => CandidateValue::State(*x),
                Value::Bool(x) => CandidateValue::Bool(*x),
                Value::Text(_) => CandidateValue::Text,
                Value::Absent { .. } => unreachable!("a candidate has a value"),
            };
            assert_eq!(c.value, expected, "series {id}");
            assert_eq!(c.quality, f.row.quality, "series {id}");
        }
    }
    if !e.pending_more {
        let expected = index
            .current_between(
                id,
                versioned,
                Bound::Excluded(written_at),
                Bound::Unbounded,
                false,
            )
            .find(|s| !bad(s))
            .map(|s| (s.row.t, s.position));
        assert_eq!(
            e.pending.map(|p| (p.t, p.position)),
            expected,
            "series {id}"
        );
    }
    !e.candidate_unsure
}

fn histories() -> impl Strategy<Value = Vec<Vec<Gen>>> {
    prop::collection::vec(prop::collection::vec(gen_fact(), 0..6), 1..40)
}

/// Checks the entries of a fold of the batches from `cut` on, on the states of the released facts below it: these
/// judged `skew` seconds after the last batch, the entries written `later` seconds after it.
fn follows_the_whole_log(h: &[Vec<Gen>], cut: usize, later: i64, skew: i64) {
    let h = history(h);
    let last = h.last().unwrap().last;
    let cut = cut.min(h.len() - 1);
    let received = h.last().unwrap().content.received_at;
    let now = received + skew * S;
    let released = index_of(&h[..cut], last);
    let kept = index_of(&h[cut..], last);
    let fold = SeriesFold::new(last);
    fold.seed_entries(h[..cut].iter().flat_map(entries_of));
    fold.below(
        released
            .fact_series()
            .map(|id| (id, state_below(&released, &kept, id, now)))
            .collect(),
        now,
    );
    for b in &h[cut..] {
        fold.batch(b);
    }
    let mut e = fold.entries(last, received + later * S).unwrap();
    for e in &mut e.entries {
        let facts = released.series_facts(e.series_id).count() as u64;
        assert_eq!(e.fact_count, kept.series_facts(e.series_id).count() as u64);
        e.fact_count += facts;
        if e.series_id == 4 {
            e.orphan_count += facts;
        }
    }
    check(&e.entries, &index_of(&h, last), e.judged_at);
}

proptest! {
    /// The bounded fold says what a full index of the same batches says: counts, latest `t`, lateness reference
    /// and orphans always; the live candidate and the next pending fact whenever it does not mark them unsure.
    #[test]
    fn the_fold_equals_a_full_index(h in histories(), later in 0i64..60) {
        let h = history(&h);
        let last = h.last().unwrap().last;
        let fold = SeriesFold::new(last);
        for b in &h {
            fold.batch(b);
        }
        let written_at = h.last().unwrap().content.received_at + later * S;
        let e = fold.entries(last, written_at).unwrap();
        prop_assert_eq!(e.through, last);
        prop_assert!(e.judged_at >= written_at);
        check(&e.entries, &index_of(&h, last), e.judged_at);
    }

    /// A fold continued from a series directory written part-way (rebuild forward from the previous generation)
    /// ends where the fold of every batch ends.
    #[test]
    fn a_fold_continued_from_a_directory_equals_the_whole_fold(h in histories(), cut in 0usize..40) {
        let h = history(&h);
        let last = h.last().unwrap().last;
        let cut = cut.min(h.len() - 1);
        let first = SeriesFold::new(last);
        for b in &h[..=cut] {
            first.batch(b);
        }
        let w0 = h[cut].content.received_at;
        let e0 = first.entries(h[cut].last, w0).unwrap();
        let continued = SeriesFold::new(last);
        continued.seed(e0.through, e0.judged_at, &e0.entries);
        for b in &h {
            continued.batch(b);
        }
        let written_at = h.last().unwrap().content.received_at + 5 * S;
        let e = continued.entries(last, written_at).unwrap();
        prop_assert_eq!(e.through, last);
        check(&e.entries, &index_of(&h, last), e.judged_at);
    }

    /// A fold of the kept log on the states of released facts, each from the newest rows a start reads back or marked
    /// unsure where the kept facts are newer, says what a full index of both says, but for the counts (Q-13620).
    #[test]
    fn a_fold_on_the_states_of_released_facts_follows_the_whole_log(
        h in histories(),
        cut in 0usize..40,
        later in 0i64..60,
        skew in prop_oneof![Just(0i64), 1i64..120],
    ) {
        follows_the_whole_log(&h, cut, later, skew);
    }

    /// Batches above the synced mark wait: the entries are as of the last batch at or below the limit given.
    #[test]
    fn batches_above_the_synced_mark_wait(h in histories(), mid in 0usize..40) {
        let h = history(&h);
        let mid = h[mid.min(h.len() - 1)].last;
        let fold = SeriesFold::new(mid);
        for b in &h {
            fold.batch(b);
        }
        let written_at = h.last().unwrap().content.received_at;
        let e = fold.entries(mid, written_at).unwrap();
        prop_assert_eq!(e.through, mid);
        check(&e.entries, &index_of(&h, mid), e.judged_at);
        let last = h.last().unwrap().last;
        let e = fold.entries(last, written_at).unwrap();
        prop_assert_eq!(e.through, last);
        check(&e.entries, &index_of(&h, last), e.judged_at);
    }
}

fn good(series: u32, dt: i64) -> Vec<Gen> {
    vec![Gen {
        series,
        dt,
        quality: 2,
        absent: false,
        future: false,
        changed_at: 0,
        unsynced: false,
        kind: 0,
    }]
}

/// The kept log's own facts ahead fall due before the released one does.
#[test]
fn a_released_fact_ahead_that_was_not_read_stays_named_after_a_kept_one_ahead_falls_due() {
    let h = [good(1, 20), good(1, 1), vec![], good(1, 26)];
    follows_the_whole_log(&h, 2, 0, 0);
}

/// The released fact due by the start's clock is ahead of the write time: the one in force then was not read.
#[test]
fn a_clock_stepped_back_after_the_start_leaves_the_candidate_of_released_facts_judged_at_the_start()
{
    for series in [1, 3] {
        let h = [[good(series, 21), good(series, 0)].concat(), good(4, 0)];
        follows_the_whole_log(&h, 2, 0, 20);
    }
}

/// Receive times rise within a generation only (`format.md` A.7 `commit_time`).
#[test]
fn released_facts_are_judged_at_the_latest_receive_time_up_to_each() {
    let h = history(&[good(1, 0), good(1, 5)]);
    let index = index_of(&h, h.last().unwrap().last);
    let mut rows: Vec<Stored> = index.series_facts(1).cloned().collect();
    rows.sort_by_key(|r| r.position);
    rows[0].received_at = T0 + 20 * S;
    let st = State::of_released(&rows, false);
    assert_eq!(st.candidate().map(|c| c.t), Some(rows[1].row.t));
    assert_eq!(st.ahead(), [None, None]);
}

#[test]
fn most_candidates_are_sure() {
    let gens: Vec<Vec<Gen>> = (0..30)
        .map(|k| {
            (1..=4)
                .map(|s| Gen {
                    series: s,
                    dt: if k % 7 == 3 { 5 } else { 0 },
                    quality: (k % 5) as u8 + 1,
                    absent: false,
                    future: false,
                    changed_at: k as u64,
                    unsynced: false,
                    kind: 0,
                })
                .collect()
        })
        .collect();
    let h = history(&gens);
    let last = h.last().unwrap().last;
    let fold = SeriesFold::new(last);
    for b in &h {
        fold.batch(b);
    }
    let written_at = T0 + 31 * S;
    let e = fold.entries(last, written_at).unwrap();
    assert_eq!(check(&e.entries, &index_of(&h, last), e.judged_at), 4);
}

#[test]
fn a_void_below_what_was_folded_stops_the_entries() {
    let h = history(&[vec![
        Gen {
            series: 1,
            dt: 0,
            quality: 3,
            absent: false,
            future: false,
            changed_at: 0,
            unsynced: false,
            kind: 0,
        };
        3
    ]]);
    let fold = SeriesFold::new(h.last().unwrap().last);
    for b in &h {
        fold.batch(b);
    }
    fold.void(at(1));
    assert_eq!(fold.entries(at(10), T0), None);
}

#[test]
fn a_pending_fact_that_falls_due_after_a_continuation_is_read_at_its_position() {
    let g = |dt, quality| Gen {
        series: 1,
        dt,
        quality,
        absent: false,
        future: true,
        changed_at: 0,
        unsynced: false,
        kind: 0,
    };
    // A suspect fact 20 s ahead, then an ordinary fact a second later; a continuation; then 60 s.
    let h = history(&[vec![g(20, 1)], vec![g(0, 3)]]);
    let last = h.last().unwrap().last;
    let whole = SeriesFold::new(last);
    for b in &h {
        whole.batch(b);
    }
    let w0 = h.last().unwrap().content.received_at;
    let e0 = whole.entries(last, w0).unwrap();
    let continued = SeriesFold::new(last);
    continued.seed(e0.through, e0.judged_at, &e0.entries);
    let later = w0 + 60 * S;
    let a = whole.entries(last, later).unwrap().entries[0];
    let b = continued.entries(last, later).unwrap().entries[0];
    let (ca, cb) = (a.candidate.unwrap(), b.candidate.unwrap());
    assert_eq!((ca.t, ca.position), (cb.t, cb.position));
    assert_eq!(ca.quality, Quality::Suspect);
    assert_eq!(
        cb.value,
        CandidateValue::AtPosition,
        "the entry held no value for it"
    );
}

#[test]
fn the_fold_follows_the_synced_mark_without_being_asked_for_entries() {
    let gens: Vec<Vec<Gen>> = (0..10)
        .map(|_| {
            vec![Gen {
                series: 1,
                dt: 0,
                quality: 3,
                absent: false,
                future: false,
                changed_at: 0,
                unsynced: false,
                kind: 0,
            }]
        })
        .collect();
    let h = history(&gens);
    let fold = SeriesFold::new(LogPos::default());
    let mark = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let m = mark.clone();
    fold.follow(move || LogPos {
        generation: 0,
        sequence: m.load(std::sync::atomic::Ordering::SeqCst),
    });
    for b in &h {
        mark.store(b.last.sequence, std::sync::atomic::Ordering::SeqCst);
        fold.batch(b);
        assert!(
            lock(&fold.fold).queued.is_empty(),
            "a batch at or below the mark waits"
        );
    }
    assert_eq!(lock(&fold.fold).applied, h.last().unwrap().last);
}

/// Series 3 (versioned) facts at `t` one second apart from `T0 + 1 s`: `(dt, quality code, changed_at)`.
fn versioned(facts: &[&[(i64, u8, u64)]]) -> Vec<ReadBatch> {
    let gens: Vec<Vec<Gen>> = facts
        .iter()
        .map(|b| {
            b.iter()
                .map(|&(dt, quality, changed_at)| Gen {
                    series: 3,
                    dt,
                    quality,
                    absent: false,
                    future: false,
                    changed_at,
                    unsynced: false,
                    kind: 0,
                })
                .collect()
        })
        .collect();
    history(&gens)
}

/// Folds `h`, continues a second fold from the first's entries after batch `cut`, and checks the continuation's
/// final entries against the full index.
fn continue_after(h: &[ReadBatch], cut: usize) -> SeriesEntry {
    let last = h.last().unwrap().last;
    let first = SeriesFold::new(last);
    for b in &h[..=cut] {
        first.batch(b);
    }
    let e0 = first
        .entries(h[cut].last, h[cut].content.received_at)
        .unwrap();
    let continued = SeriesFold::new(last);
    continued.seed(e0.through, e0.judged_at, &e0.entries);
    for b in h {
        continued.batch(b);
    }
    let e = continued
        .entries(last, h.last().unwrap().content.received_at + S)
        .unwrap();
    check(&e.entries, &index_of(h, last), e.judged_at);
    *e.entries.iter().find(|e| e.series_id == 3).unwrap()
}

#[test]
fn a_continued_versioned_series_does_not_take_a_version_a_bad_one_before_the_file_outranks() {
    // Before the file: a good fact at t=2 and a bad one at t=5 of version 3. After it: version 1 of t=5, outranked.
    let h = versioned(&[&[(1, 3, 0)], &[(3, 0, 3)], &[(2, 3, 1)]]);
    let e = continue_after(&h, 2);
    assert!(e.candidate_unsure || e.candidate.is_some_and(|c| c.t == T0 + 2 * S));
}

#[test]
fn a_bad_version_after_the_file_does_not_hide_that_one_before_it_may_outrank_a_good_one() {
    // Before the file: a good fact at t = 2 s and a bad one at t = 5 s of version 3. After it, both at t = 5 s and
    // version 1: a bad one, then a good one.
    let h = versioned(&[&[(1, 3, 0)], &[(3, 0, 3)], &[(2, 0, 1)], &[(1, 3, 1)]]);
    let e = continue_after(&h, 2);
    assert!(e.candidate_unsure || e.candidate.is_some_and(|c| c.t == T0 + 2 * S));
}

#[test]
fn a_continued_pending_fact_of_a_versioned_series_has_no_rank_to_keep_it() {
    // Before the file: version 3 of t = 30 s, ahead. After it: version 1 of the same `t`, which it outranks.
    let h = versioned(&[&[(29, 3, 3)], &[(28, 3, 1)], &[(0, 3, 0)]]);
    let e = continue_after(&h, 1);
    assert!(e.pending_more || e.pending.is_some_and(|p| p.position.sequence == 4));
}

/// The latch's find of batch `lost`, met between the batches before and after it, at byte `start` of segment 1.
fn found(h: &[ReadBatch], lost: usize, start: u64) -> Vec<crate::durable::loss::Find> {
    use kvik_log::scan::{InvalidRegion, LossCause as ScanCause};
    let region = ReadEvent::Corruption {
        file_id: 1,
        generation: h[lost].first.generation,
        earlier: false,
        region: InvalidRegion {
            start,
            end: start + 64,
            last_sequence_before: Some(h[lost - 1].last.sequence),
            first_sequence_after: Some(h[lost + 1].first.sequence),
            cause: ScanCause::Corruption,
        },
        through: None,
    };
    let events = [
        ReadEvent::Batch(h[lost - 1].clone()),
        region,
        ReadEvent::Batch(h[lost + 1].clone()),
    ];
    crate::durable::loss::Finder::default().apply(&events, h.last().unwrap().last)
}

/// A loss found ahead of what the fold took, and found again once the fold has passed over it (its batch never
/// arrives), leaves the fold whole; a loss found at a batch it folded stops it (Q-952).
#[test]
fn a_loss_found_ahead_of_the_fold_leaves_it_whole_and_one_behind_it_stops_it() {
    use crate::durable::loss::Latch;
    let one = Gen {
        series: 1,
        dt: 0,
        quality: 3,
        absent: false,
        future: false,
        changed_at: 0,
        unsynced: false,
        kind: 0,
    };
    let h = history(&vec![vec![one]; 10]);
    let fold = SeriesFold::new(h.last().unwrap().last);
    let latch = Arc::new(Latch::default());
    fold.watch_losses(latch.clone(), &[]);
    for b in &h[..4] {
        fold.batch(b);
    }
    latch.note(&found(&h, 6, 600));
    for (k, b) in h.iter().enumerate().skip(4) {
        if k != 6 {
            fold.batch(b);
        }
    }
    assert!(fold.entries(h.last().unwrap().last, T0).is_some());
    latch.note(&found(&h, 6, 600));
    assert!(fold.entries(h.last().unwrap().last, T0).is_some());
    latch.note(&found(&h, 2, 200));
    assert!(fold.entries(h.last().unwrap().last, T0).is_none());
}

fn recorded(first: LogPos, last: LogPos) -> LostRange {
    LostRange {
        positions: None,
        identity: (first.generation, first.sequence),
        first: (first.generation, first.sequence),
        last: (last.generation, last.sequence),
        file_id: 1,
        offset: 200,
        length: 64,
        cause: kvik_log::manifest::LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    }
}

/// Q-12631: a find the manifest's lost ranges held at the start stops nothing; one that reaches past them does.
#[test]
fn a_loss_recorded_at_the_start_and_found_again_behind_the_fold_leaves_it_whole() {
    use crate::durable::loss::Latch;
    let one = Gen {
        series: 1,
        dt: 0,
        quality: 3,
        absent: false,
        future: false,
        changed_at: 0,
        unsynced: false,
        kind: 0,
    };
    let h = history(&vec![vec![one.clone(), one]; 10]);
    let head = h.last().unwrap().last;
    for (range, whole) in [
        (recorded(h[2].first, h[2].last), true),
        (recorded(at(h[2].first.sequence + 1), h[2].last), false),
        (recorded(h[2].first, h[2].first), false),
        (
            recorded(at(head.sequence + 1), at(head.sequence + 2)),
            false,
        ),
    ] {
        let fold = SeriesFold::new(head);
        let latch = Arc::new(Latch::default());
        fold.watch_losses(latch.clone(), std::slice::from_ref(&range));
        for (k, b) in h.iter().enumerate() {
            if k != 2 {
                fold.batch(b);
            }
        }
        latch.note(&found(&h, 2, 200));
        assert_eq!(fold.broken(), !whole, "{range:?}");
        assert_eq!(fold.entries(head, T0).is_some(), whole, "{range:?}");
    }
}

/// Q-12661: a batch with one position in a recorded range stops the fold, folded or waiting; one beside it does not.
#[test]
fn a_batch_that_reaches_into_a_recorded_range_stops_the_fold() {
    use crate::durable::loss::Latch;
    let one = Gen {
        series: 1,
        dt: 0,
        quality: 3,
        absent: false,
        future: false,
        changed_at: 0,
        unsynced: false,
        kind: 0,
    };
    let h = history(&vec![vec![one.clone(), one.clone(), one]; 3]);
    let (b, head) = (&h[1], h[2].last);
    let other = |p: LogPos| LogPos {
        generation: p.generation + 1,
        ..p
    };
    for (range, whole) in [
        (recorded(h[0].first, b.first), false),
        (recorded(b.last, h[2].last), false),
        (
            recorded(at(b.first.sequence + 1), at(b.first.sequence + 1)),
            false,
        ),
        (recorded(h[0].first, h[2].last), false),
        (recorded(h[0].first, h[0].last), true),
        (recorded(h[2].first, h[2].last), true),
        (recorded(other(b.first), other(b.last)), true),
    ] {
        for synced in [head, LogPos::default()] {
            let fold = SeriesFold::new(synced);
            fold.watch_losses(Arc::new(Latch::default()), std::slice::from_ref(&range));
            fold.batch(b);
            assert_eq!(fold.broken(), !whole, "{range:?}");
            assert_eq!(fold.entries(head, T0).is_some(), whole, "{range:?}");
        }
    }
}

/// The latch's find of [`over_a_restore`]'s second batch, the last of its segment in generation 0.
fn found_before_the_restore(h: &[ReadBatch]) -> Vec<crate::durable::loss::Find> {
    use kvik_log::scan::{InvalidRegion, LossCause as ScanCause};
    let region = ReadEvent::Corruption {
        file_id: 1,
        generation: 0,
        earlier: true,
        region: InvalidRegion {
            start: 200,
            end: 264,
            last_sequence_before: Some(h[0].last.sequence),
            first_sequence_after: None,
            cause: ScanCause::Corruption,
        },
        through: Some(h[1].last.sequence),
    };
    crate::durable::loss::Finder::default().apply(
        &[
            ReadEvent::Batch(h[0].clone()),
            region,
            ReadEvent::Batch(h[2].clone()),
        ],
        h[2].last,
    )
}

/// Three batches of two facts, the last in generation 1 from its first position.
fn over_a_restore() -> Vec<ReadBatch> {
    let one = Gen {
        series: 1,
        dt: 0,
        quality: 3,
        absent: false,
        future: false,
        changed_at: 0,
        unsynced: false,
        kind: 0,
    };
    let mut h = history(&vec![vec![one.clone(), one]; 3]);
    let first = |sequence| LogPos {
        generation: 1,
        sequence,
    };
    (h[2].first, h[2].last) = (first(1), first(2));
    h[2].content.first_sequence = 1;
    h
}

#[test]
fn a_loss_in_an_older_generation_behind_the_fold_stops_it() {
    use crate::durable::loss::Latch;
    let h = over_a_restore();
    let head = h[2].last;
    let fold = SeriesFold::new(head);
    let latch = Arc::new(Latch::default());
    fold.watch_losses(latch.clone(), &[]);
    h.iter().for_each(|b| fold.batch(b));
    assert!(fold.entries(head, T0).is_some());
    latch.note(&found_before_the_restore(&h));
    assert!(fold.broken());
    assert!(fold.entries(head, T0).is_none());
}

/// Q-12631 across a restore.
#[test]
fn a_recorded_range_of_an_older_generation_found_again_is_passed_over() {
    use crate::durable::loss::Latch;
    let h = over_a_restore();
    let head = h[2].last;
    let (first, last) = (h[1].first, h[1].last);
    let new = |p: LogPos| LogPos { generation: 1, ..p };
    assert!(
        new(first) > head,
        "no batch in the other generation's range"
    );
    for (range, whole) in [
        (recorded(first, last), true),
        (recorded(first, first), false),
        (recorded(new(first), new(last)), false),
    ] {
        let fold = SeriesFold::new(head);
        let latch = Arc::new(Latch::default());
        fold.watch_losses(latch.clone(), std::slice::from_ref(&range));
        fold.batch(&h[0]);
        fold.batch(&h[2]);
        latch.note(&found_before_the_restore(&h));
        assert_eq!(fold.broken(), !whole, "{range:?}");
        assert_eq!(fold.entries(head, T0).is_some(), whole, "{range:?}");
    }
}

#[test]
fn facts_not_read_below_the_kept_log_leave_the_candidate_unsure_until_a_later_good_fact() {
    let good = |t: i64, sequence: u64| Stored {
        position: at(sequence),
        received_at: T0,
        row: FactRow {
            series_id: 1,
            t: T0 + t,
            quality: Quality::Good,
            flags: FactFlags::default(),
            value: Value::F64(1),
            changed_at: None,
        },
    };
    let apply = |st: &mut State, s: &Stored| {
        st.apply(&s.row, s.position, s.received_at, false, T0 + 1_000);
    };
    let mut st = State::default();
    st.unread_to(T0 + 10, T0 + 1_000);
    assert!(st.unsure());
    apply(&mut st, &good(10, 5));
    assert!(st.unsure(), "at the same `t`");
    apply(&mut st, &good(11, 6));
    assert!(!st.unsure());
    assert_eq!(st.latest(), (Some(T0 + 11), Some(T0 + 11)));
    let e = st.entry(1, true);
    assert!(!e.pending_more, "nothing unread was ahead");
    let mut st = State::default();
    st.unread_to(T0 + 2_000, T0 + 1_000);
    assert!(st.entry(1, true).pending_more);
}

#[test]
fn released_facts_leave_the_counts_to_the_kept_log_and_the_last_arrival_to_the_highest_position() {
    let row = |t: i64, sequence: u64, late: bool| Stored {
        position: at(sequence),
        received_at: T0 + sequence as i64,
        row: FactRow {
            series_id: 1,
            t: T0 + t,
            quality: Quality::Good,
            flags: FactFlags {
                late,
                ..FactFlags::default()
            },
            value: Value::F64(1),
            changed_at: None,
        },
    };
    let mut st = State::of_released(&[row(2, 1, true)], false);
    st.arrived(&row(1, 2, true));
    let e = st.entry(1, true);
    assert_eq!((e.fact_count, e.latest_t), (0, Some(T0 + 2)));
    let counts = e.counts.unwrap();
    assert_eq!((counts.late, counts.last_received_at), (0, T0 + 2));
    assert_eq!(st.last_arrival(), Some(T0 + 2));
}

/// Q-13609; the mark lasts in the file too, where it stands until a fact later than the write time.
#[test]
fn a_state_with_unread_facts_is_unsure_until_a_later_good_fact() {
    use kvik_log::directory::{Frame, series::SeriesDirectory};

    let now = T0 + 20 * S;
    let fact = |seconds: i64, quality| FactRow {
        series_id: 1,
        t: T0 + seconds * S,
        quality,
        flags: FactFlags::default(),
        value: Value::F64(1.0f64.to_bits()),
        changed_at: None,
    };
    let mut unread = State::default();
    unread.unread_to(T0 + 10 * S, now);
    let entry = unread.entry(1, true);
    assert_eq!(
        (entry.candidate, entry.candidate_unsure, entry.latest_t),
        (None, true, Some(T0 + 10 * S))
    );
    let frame = Frame {
        generation: 1,
        file_id: 1,
        written_at: now,
    };
    let file = SeriesDirectory {
        through: at(5),
        lost: 0,
        stamp: None,
        judged_at: now,
        complete: true,
        entries: vec![entry],
    };
    let bytes = file.encode(frame, [7; 16]).unwrap();
    let (_, read) = SeriesDirectory::decode(&bytes, &[7; 16]).unwrap();
    assert_eq!(read.entries, [entry]);

    let continued = State::of_entry(&read.entries[0], now);
    for (mut st, clears) in [(unread, 11), (continued, 21)] {
        assert_eq!((st.candidate(), st.unsure()), (None, true));
        let ahead = T0 + 60 * S;
        let mut apply = |k: u64, f: FactRow| {
            st.apply(&f, at(k), now, false, ahead);
            (st.candidate().map(|c| c.t), st.unsure())
        };
        let last = T0 + (clears - 1) * S;
        assert_eq!(
            apply(6, fact(clears - 1, Quality::Good)),
            (Some(last), true)
        );
        assert_eq!(apply(7, fact(clears, Quality::Bad)), (Some(last), true));
        let later = Some(T0 + clears * S);
        assert_eq!(apply(8, fact(clears, Quality::Good)), (later, false));
    }
}

#[test]
fn a_reread_is_asked_for_once_and_only_a_loss_the_run_did_not_start_with_ends_the_series_directory()
{
    let one = Gen {
        series: 1,
        dt: 0,
        quality: 3,
        absent: false,
        future: false,
        changed_at: 0,
        unsynced: false,
        kind: 0,
    };
    let h = history(&vec![vec![one]; 10]);
    let end = h.last().unwrap().last;
    let range = |b: &ReadBatch| {
        let p = |p: LogPos| (p.generation, p.sequence);
        (p(b.first), p(b.last))
    };
    let known = LostRange {
        identity: range(&h[2]).0,
        first: range(&h[2]).0,
        last: range(&h[2]).1,
        file_id: 1,
        offset: 0,
        length: 0,
        cause: kvik_log::manifest::LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        positions: None,
    };
    let of = || {
        let hook = of_fold(
            SeriesFold::new(end),
            &Arc::default(),
            std::slice::from_ref(&known),
        );
        // The lost one is not read: one that reads whole ends the directory (Q-13774).
        for b in h[..2].iter().chain(&h[3..6]) {
            hook.fold.batch(b);
        }
        hook
    };
    let hook = of();
    assert!(!hook.reread());
    let ahead = (range(&h[8]).0, range(&h[8]).1);
    hook.ask_reread(&[range(&h[2]), ahead]);
    assert!(hook.reread(), "asked");
    assert!(!hook.reread(), "taken");
    assert!(!hook.series_void());
    assert!(hook.fold.entries(end, T0).is_some());
    let hook = of();
    // A loss that reaches past the one known is another.
    hook.ask_reread(&[(range(&h[2]).0, range(&h[3]).1)]);
    assert!(hook.reread() && hook.series_void());
    assert!(hook.fold.entries(end, T0).is_none());
}

mod lost;
