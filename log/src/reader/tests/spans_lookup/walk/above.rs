//! Lookups above one bound after another.

use super::*;

/// The newest whole segment that ends at or below `bound`, or 0, and whether every segment there above it is whole and
/// none that holds a position above `bound` was removed: a new reader then has no reason to call a range incomplete.
fn above_whole(h: &History, bound: Position) -> (u64, bool) {
    let ids: BTreeSet<u64> = h.facts.iter().map(|f| f.file_id).collect();
    let ends = ids.into_iter().filter_map(|id| Some((id, h.end_of(id)?)));
    let ends: BTreeMap<u64, Position> = ends.collect();
    let there = |id: &u64| !h.gone(id);
    let sound = |id: &u64| there(id) && !h.damaged.contains(id);
    let below = ends.iter().rev();
    let mut below = below.filter(|(id, end)| **end <= bound && sound(id));
    let from = below.next().map_or(0, |e| *e.0);
    let hurt = |id: &u64| *id > from && there(id) && h.damaged.contains(id);
    // The segments missing side by side leave one hole, with what they were cut by before; it is judged whole (Q-13724).
    let ids: BTreeSet<u64> = h.facts.iter().map(|f| f.file_id).collect();
    let past = |id: &u64| h.facts.iter().any(|f| f.file_id == *id && f.at > bound);
    let mut runs = vec![(false, false)];
    for id in &ids {
        if there(id) {
            runs.push((false, false));
        } else if let Some((removed, over)) = runs.last_mut() {
            *removed |= h.removed.contains(id);
            *over |= past(id);
        }
    }
    let lost = runs.contains(&(true, true));
    let untold = (0..h.generation).any(|g| released_twice_over(h, g, bound));
    (from, !lost && !untold && !ends.keys().any(hurt))
}

/// Whether below the lowest segment there of `generation` some are lost and some released, with a position above
/// `bound`, and a newer generation's are released as well: the end of the older prefix is then not known (Q-13453).
fn released_twice_over(h: &History, generation: u32, bound: Position) -> bool {
    let own = || h.facts.iter().filter(|f| f.at.generation == generation);
    let low = own().map(|f| f.file_id).find(|id| !h.gone(id));
    let gone = || own().filter(|f| low.is_none_or(|l| f.file_id < l));
    let newer = |f: &Written| f.at.generation > generation && h.released.contains(&f.file_id);
    gone().any(|f| h.lost.contains(&f.file_id))
        && gone().any(|f| h.released.contains(&f.file_id))
        && gone().any(|f| f.at > bound)
        && h.facts.iter().any(newer)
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
            let held = l.took.iter().any(|id| h.dropped.contains(id))
                || l.took.range(from..).any(|id| h.held_back(id));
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

/// Q-13723: cut short twice, the segment ends at the bound only the second time, and one a fact was taken from is gone
/// below it. Then the same after a restore.
#[test]
fn a_segment_cut_short_again_to_end_at_the_bound_is_the_floor_of_a_reader_that_knew_its_end() {
    let up = |(op, rise)| (op, rise, None);
    let one = Op::Write(1, 1, 0);
    let by_walk = [
        (Op::Return(0), 230),
        (Op::Drop(50_554), 209),
        (Op::LosePart(57_657, false), 136),
        (Op::Drop(2_948), 214),
        (one, 241),
        (Op::Drop(0), 141),
    ];
    let restored = [
        (Op::Return(0), 91),
        (Op::Seal, 42),
        (Op::Seal, 135),
        (one, 81),
        (Op::Remove(39_320), 230),
        (Op::Drop(56), 71),
        (Op::Seal, 126),
        (Op::Restore, 137),
        (one, 237),
        (Op::Drop(0), 111),
    ];
    for ops in [&by_walk[..], &restored] {
        above_bounds(ops.iter().copied().map(up).collect(), (4 << 20, None)).unwrap();
    }
}

/// A lost segment beside a prefix released in its own generation and in a newer one: what is below the lowest one there
/// is explained until the second release, and then a hole.
#[test]
fn a_segment_lost_above_a_prefix_released_in_two_generations_leaves_a_hole_below_the_lowest() {
    let ops = [
        Op::Seal,
        Op::Release(2),
        Op::Lose(0),
        Op::Restore,
        Op::Seal,
        Op::ReleaseOwn(1),
    ];
    let up = |op| (op, 0, None);
    above_bounds(ops.into_iter().map(up).collect(), (4 << 20, None)).unwrap();
    let mut h = History::new();
    let wanted: Vec<_> = (0..4).map(all_of).collect();
    for op in ops {
        h = h.apply(op);
        let within = Within {
            above: Some(h.facts[0].at),
            ..Within::default()
        };
        for mut l in [Lives::new(h.w.reader()), Lives::walks(h.w.reader())] {
            let got = look(&h, &mut l, &wanted, within, None).unwrap();
            let last = matches!(op, Op::ReleaseOwn(_));
            assert_eq!((got.complete, got.hole.is_some()), (vec![!last; 4], last));
        }
    }
}

proptest! {
    #[test]
    fn lookups_above_a_rising_bound_equal_the_log_read_whole(
        ops in prop::collection::vec((op(), any::<u8>(), prop::option::weighted(0.2, any::<u8>())), 1..16),
        spans in spans(),
    ) {
        above_bounds(ops, spans)?;
    }
}
