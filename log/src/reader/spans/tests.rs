use proptest::prelude::*;

use super::*;

mod world;
use world::{asked, cut, is_subset, pick, position, wanted, world};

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
    s.push(&sealed(id, read), &mut |_| true)
}

fn sealed(id: u64, read: Option<(i64, &[IndexRecord])>) -> Sealed<'_> {
    Sealed {
        generation: 1,
        file_id: id,
        base_sequence: 10 * id,
        last_sequence: read.map(|_| 10 * id + 9),
        read: read.map(|(first_commit_time, records)| Read {
            first_commit_time,
            records,
        }),
    }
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
        + s.holes.capacity() * size_of::<Hole>()
        + (s.opaque.len() + s.gone.len()) * ENTRY_BYTES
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
        prop_assert!(got.iter().all(|k| w.live().any(|(live, _)| live == *k)));
        for (k, s) in w.live() {
            let inside = above.is_none_or(|p| s.at(s.last) > p) && upto.is_none_or(|p| s.at(s.first) <= p);
            let needed = s.opaque() || (inside && wanted.iter().any(|w| s.meets(w)));
            prop_assert!(!needed || got.binary_search(&k).is_ok(), "slot {} of {:?}", k, got);
            let name = w.spans.name(k).unwrap();
            prop_assert_eq!((name.generation, name.file_id), (s.generation, s.file_id));
        }
        prop_assert_eq!(w.spans.holes(), w.holes());
        let present: Vec<u32> = w.live().map(|(k, _)| k).collect();
        prop_assert_eq!(w.spans.present().collect::<Vec<_>>(), present);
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
        let mut s = SealedSpans::within(SPANS_BYTES);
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
    let mut s = SealedSpans::within(SPANS_BYTES);
    take(&mut s, 1, 0, &[rec(1, 10, 5)]);
    take(&mut s, 2, 0, &[rec(1, 5, 10)]);
    // The walk's own test matches the inverted record for this range.
    assert_eq!(chosen(&s, 1, 0, 20), [0, 1]);
    assert_eq!(chosen(&s, 2, 700, 800), [0]);
    assert_eq!(s.reach_before(1, 20, None), Reach::Unknown);
}

#[test]
fn a_range_that_ends_before_it_begins_chooses_only_the_opaque_segments() {
    let mut s = SealedSpans::within(SPANS_BYTES);
    take(&mut s, 1, 0, &[rec(1, 0, 10)]);
    assert_eq!(push(&mut s, 2, None), Pushed::Taken);
    assert_eq!(chosen(&s, 1, 10, 9), [1]);
}

#[test]
fn records_out_of_order_make_their_segment_always_chosen() {
    let mut s = SealedSpans::within(SPANS_BYTES);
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
    let mut s = SealedSpans::within(SPANS_BYTES);
    let given = [(1, 3), (1, 4), (1, 9), (2, 10), (2, 11)];
    for (generation, file_id) in given {
        let sealed = Sealed {
            generation,
            file_id,
            base_sequence: 0,
            last_sequence: None,
            read: None,
        };
        assert_eq!(s.push(&sealed, &mut |_| true), Pushed::Taken);
        assert_eq!(s.push(&sealed, &mut |_| true), Pushed::Refused);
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
    let mut s = SealedSpans::within(SPANS_BYTES);
    take(&mut s, 1, 0, &of(131_000));
    take(&mut s, 2, 0, &of(131_000));
    assert_eq!(push(&mut s, 3, Some((0, &of(132_000)))), Pushed::Full);
    assert_eq!(s.bases.len(), 1);
    // Whole all the same (Q-12829).
    assert_eq!(chosen(&s, 131_999, 0, 1), [0, 1, 2]);
    assert_eq!(s.name(2).map(|n| n.file_id), Some(3));
}

#[test]
fn releasing_every_segment_forgets_a_partly_filled_block() {
    let mut s = SealedSpans::sized(SPANS_BYTES, 1, 4);
    take(&mut s, 1, 0, &[rec(1, 0, 10)]);
    take(&mut s, 2, 0, &[rec(1, 0, 10)]);
    s.release_below(3);
    assert_eq!((s.blocks[0].series.len(), s.spans), (0, 0));
    assert_eq!(s.reach_before(1, 50, None), Reach::Nothing);
    take(&mut s, 3, 0, &[rec(1, 20, 30)]);
    assert_eq!(s.reach_before(1, 25, None), Reach::AtMost(25));
    assert_eq!(s.reach_before(1, 19, None), Reach::Nothing);
}

#[test]
fn coarsening_halves_the_larger_of_the_runs_and_the_blocks() {
    for (series, want) in [(1u32, (2, 64)), (400, (1, 128))] {
        let records: Vec<_> = (0..series).map(|id| rec(id, 0, 1)).collect();
        let mut s = SealedSpans::sized(SPANS_BYTES, 1, 64);
        for id in 1..=128 {
            take(&mut s, id, 0, &records);
        }
        assert!(s.coarsen());
        assert_eq!((s.run_len, s.block_len), want, "{series}");
    }
}

#[test]
fn a_summary_exactly_at_its_bytes_is_not_coarsened() {
    let two = |cap| {
        let mut s = SealedSpans::sized(cap, 1, 1);
        take(&mut s, 1, 0, &[rec(1, 0, 10)]);
        take(&mut s, 2, 0, &[rec(1, 0, 10)]);
        s
    };
    let bytes = two(SPANS_BYTES).bytes();
    assert_eq!(two(bytes).block_len, 1);
    assert_eq!(two(bytes - 1).block_len, 2);
}

#[test]
fn the_end_is_the_last_segment_and_its_last_sequence_where_known() {
    let mut s = SealedSpans::within(SPANS_BYTES);
    let end = |file_id, last_sequence| {
        Some(End {
            generation: 1,
            file_id,
            last_sequence,
        })
    };
    take(&mut s, 1, 0, &[]);
    assert_eq!(s.end, end(1, Some(19)));
    assert_eq!(push(&mut s, 2, None), Pushed::Taken);
    assert_eq!(s.end, end(2, None));
}

#[test]
fn a_series_span_takes_32_bytes() {
    assert_eq!(size_of::<SeriesSpan>(), 32);
}

#[test]
fn the_summary_of_a_million_segments_stays_within_its_bytes() {
    for (segments, series) in [(105_120u64, 400u32), (105_120, 2_000), (1_000_000, 400)] {
        let mut s = SealedSpans::within(SPANS_BYTES);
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
        let from = (segments as i64 / 2) * STEP;
        let hour = chosen(&s, 7, from, from + 3_600 * SEC - 1);
        assert!((12..=12 + 2 * s.run_len as usize).contains(&hour.len()));
    }
}

#[test]
fn an_opaque_slot_filled_later_keeps_the_placeholder_rule() {
    let base = 1_700_000_000 * SEC;
    let fill = |s: &mut SealedSpans, id: u64, at: i64| {
        let records = [rec(id as u32, at, at)];
        let slot = s.slot_of(id).unwrap();
        let of = sealed(id, Some((at, &records)));
        assert_eq!(
            s.fill(
                slot,
                &of,
                (Some(10 * id - 1), Some(10 * id + 10)),
                &mut |_| { true }
            ),
            Pushed::Taken
        );
        assert!(chosen(s, id as u32, at, at).contains(&slot));
        assert!(!s.is_opaque(slot));
    };
    // Undated: the first commit time known replaces every placeholder.
    let mut s = SealedSpans::sized(SPANS_BYTES, 1, 4);
    for id in 1..=3 {
        assert_eq!(push(&mut s, id, None), Pushed::Taken);
    }
    assert_eq!(s.opaque(), [0, 1, 2]);
    fill(&mut s, 1, base);
    assert_eq!(s.bases, [base; 3]);
    // Dated: the slot is measured from the base its run was given, which stays.
    fill(&mut s, 2, base + 900 * SEC);
    assert_eq!(s.bases, [base; 3]);
    let of = s.blocks[0].series[1];
    assert_eq!((of.early, of.late), (900, 900));
    assert_eq!(s.end().unwrap().last_sequence, None);
    fill(&mut s, 3, base);
    assert_eq!(s.end().unwrap().last_sequence, Some(39));
    assert_eq!(s.candidates(&[], None, None), [0; 0]);
    assert_eq!((s.blocks[0].first, s.blocks[0].last), (pos(10), pos(39)));
    assert!(s.holes().is_empty());
}

#[test]
fn a_forgotten_slot_is_never_chosen_and_its_gap_joins_its_neighbours() {
    let hole = |prev, file_id| Hole {
        generation: 1,
        prev,
        file_id,
        first: 10 * prev + 10,
        last: 10 * file_id - 1,
    };
    let mut s = SealedSpans::sized(SPANS_BYTES, 1, 2);
    for id in [1, 2, 3, 5, 6] {
        take(&mut s, id, 0, &[rec(1, 0, 10)]);
    }
    assert_eq!(push(&mut s, 7, None), Pushed::Taken);
    assert_eq!(s.holes(), [hole(3, 5)]);
    let mut forget = |slot, ends| {
        assert_eq!(s.forget(slot, ends, &mut |_| true), Pushed::Taken);
        (
            s.holes().to_vec(),
            chosen(&s, 1, 0, 10),
            s.end().map(|e| (e.file_id, e.last_sequence)),
        )
    };
    let opaque = Some((7, None));
    // Interior, beside a gap: one gap over both.
    let got = forget(2, (Some(29), Some(50)));
    assert_eq!(got, (vec![hole(2, 5)], vec![0, 1, 3, 4, 5], opaque));
    // The lowest leaves none.
    let got = forget(0, (None, Some(20)));
    assert_eq!(got, (vec![hole(2, 5)], vec![1, 3, 4, 5], opaque));
    let got = forget(1, (None, Some(50)));
    assert_eq!(got, (vec![], vec![3, 4, 5], opaque));
    // The last: the one below is the end.
    let got = forget(5, (Some(69), None));
    assert_eq!(got, (vec![], vec![3, 4], Some((6, Some(69)))));
    assert_eq!(forget(5, (Some(69), None)), got);
    take(&mut s, 8, 0, &[rec(1, 0, 10)]);
    assert_eq!(s.holes(), [hole(6, 8)]);
    assert_eq!((s.slot_of(7), s.slot_of(8)), (None, Some(6)));
    assert_eq!(s.neighbours(6), (Some(4), None));
    s.explain(&hole(5, 8));
    assert_eq!(s.holes(), [hole(6, 8)]);
    s.explain(&hole(6, 8));
    assert!(s.holes().is_empty());
    s.release_below(8);
    assert!(s.gone.is_empty());
}

#[test]
fn a_released_slot_let_go_alone_leaves_the_gap_after_it_to_the_slot_below() {
    let summary = || {
        let mut s = SealedSpans::within(SPANS_BYTES);
        for (generation, id) in [(1, 1), (1, 3), (1, 5), (2, 8), (2, 10)] {
            let at = Sealed {
                generation,
                base_sequence: id * 10,
                last_sequence: Some(id * 10 + 9),
                ..sealed(id, Some((0, &[])))
            };
            assert_eq!(s.push(&at, &mut |_| true), Pushed::Taken);
        }
        s
    };
    let hole = |generation, prev, file_id, first| Hole {
        generation,
        prev,
        file_id,
        first,
        last: file_id * 10 - 1,
    };
    let [a, b, c] = [hole(1, 1, 3, 20), hole(1, 3, 5, 40), hole(2, 8, 10, 90)];
    let go = |slot| {
        let mut s = summary();
        assert_eq!(s.holes(), [a, b, c]);
        assert_eq!(s.let_go(slot, &mut |_| true), Pushed::Taken);
        let end = s.end().map(|e| (e.file_id, e.last_sequence));
        (s.holes().to_vec(), end)
    };
    let end = Some((10, Some(109)));
    assert_eq!(go(1), (vec![Hole { prev: 1, ..b }, c], end));
    assert_eq!(go(2), (vec![a, c], end), "none before another generation");
    assert_eq!(go(0), (vec![b, c], end), "none below the lowest");
    assert_eq!(go(3), (vec![a, b], end), "none across generations");
    assert_eq!(go(4), (vec![a, b], Some((8, Some(109)))));
}

#[test]
fn a_slot_that_ends_elsewhere_has_its_gap_noted_again() {
    let mut s = SealedSpans::within(SPANS_BYTES);
    let at = |id: u64| Sealed {
        base_sequence: id * 100,
        last_sequence: Some(id * 100 + 99),
        ..sealed(id, Some((0, &[])))
    };
    for id in 1..=3 {
        assert_eq!(s.push(&at(id), &mut |_| true), Pushed::Taken);
    }
    assert!(s.holes().is_empty());
    let hole = |first| Hole {
        generation: 1,
        prev: 2,
        file_id: 3,
        first,
        last: 299,
    };
    // Twice, the second time shorter still, and then as it was.
    for (last, holes) in [
        (280, vec![hole(281)]),
        (250, vec![hole(251)]),
        (299, vec![]),
    ] {
        let end = s.end();
        assert_eq!(
            s.reend(1, Some(last), Some(300), &mut |_| true),
            Pushed::Taken
        );
        assert_eq!((s.holes(), s.end()), (&holes[..], end));
    }
    assert_eq!(s.reend(2, Some(390), None, &mut |_| true), Pushed::Taken);
    let end = s.end().unwrap();
    assert_eq!((end.file_id, end.last_sequence), (3, Some(390)));
    assert!(s.holes().is_empty());
    assert_eq!(s.push(&at(4), &mut |_| true), Pushed::Taken);
    let [h] = s.holes() else {
        panic!("{:?}", s.holes())
    };
    assert_eq!((h.prev, h.first, h.last), (3, 391, 399));
}

#[test]
fn each_step_asks_for_the_room_it_takes_and_changes_nothing_without_it() {
    let records: Vec<_> = (0..40).map(|id| rec(id, 0, 1)).collect();
    let mut s = SealedSpans::sized(6_000, 1, 1);
    let mut coarsened = 0;
    for id in 1..200u64 {
        let of = sealed(id, Some((0, &records)));
        let (before, slots) = (s.bytes(), s.slots());
        let opens = slots % s.block_len == 0;
        assert_eq!(s.push(&of, &mut |_| false), Pushed::Full);
        assert_eq!((s.bytes(), s.slots()), (before, slots));
        let mut asked = Vec::new();
        assert_eq!(
            s.push(&of, &mut |b| {
                asked.push(b);
                true
            }),
            Pushed::Taken
        );
        // A new block's spans, or no copy of the one that holds each series already.
        let spans = if opens {
            40 * size_of::<SeriesSpan>()
        } else {
            0
        };
        assert!(asked[0] >= before + spans);
        assert!(asked.iter().all(|&b| b >= s.bytes()));
        coarsened += asked.len() - 1;
    }
    assert!(coarsened >= 3);
}
