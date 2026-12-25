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
    (from, !lost && !ends.keys().any(hurt))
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

proptest! {
    #[test]
    fn lookups_above_a_rising_bound_equal_the_log_read_whole(
        ops in prop::collection::vec((op(), any::<u8>(), prop::option::weighted(0.2, any::<u8>())), 1..16),
        spans in spans(),
    ) {
        above_bounds(ops, spans)?;
    }
}
