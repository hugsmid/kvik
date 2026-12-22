//! What the summary of the sealed segments costs, and how it follows the log.

use super::*;

fn look(r: &mut LogReader, wanted: &[Wanted]) -> Lookup {
    r.lookup(wanted, &NONE).unwrap()
}

fn whole(got: &Lookup) -> bool {
    got.complete.iter().all(|&c| c)
}

fn facts_of(w: &World, names: &[SegmentName]) -> usize {
    names
        .iter()
        .map(|&n| w.sequences(n))
        .map(|(a, z)| (z - a + 1) as usize)
        .sum()
}

#[test]
fn a_lookup_opens_as_many_segments_at_1_000_seals_as_at_10_000() {
    let mut w = Timed::new();
    let mut costs = Vec::new();
    for sealed in [1_000, 10_000] {
        w.seal(sealed);
        let all = w.sealed();
        let (mut r, seen) = watched(&mut w, SetAside::default());
        // Room for some hundred indexes.
        r.caches.limit(64 << 10, PIECE);
        look(&mut r, &[all_of(9)]);
        let (_, indexes, listings) = seen.take();
        assert_eq!((indexes, listings), (all.len() as u64, 1));
        // One range near the start, one near the end, its index held since the first lookup; then the first again.
        for at in [3, all.len() - 3, 3] {
            let got = look(&mut r, &times_of(&w, all[at]));
            assert!(whole(&got));
            assert_eq!(got.facts.len(), facts_of(&w, &all[at..=at]));
            costs.push(seen.take());
        }
    }
    assert_eq!(costs[..3], costs[3..]);
    assert!(costs.iter().all(|c| c.0 <= 12 && c.2 == 0), "{costs:?}");
    assert_eq!(
        costs.iter().map(|c| c.1).collect::<Vec<_>>(),
        [1, 0, 0, 1, 0, 0]
    );
}

#[test]
fn a_new_seal_costs_one_index_read() {
    let mut w = Timed::new();
    w.seal(5);
    let (mut r, seen) = watched(&mut w, SetAside::default());
    look(&mut r, &[all_of(9)]);
    for sealed in [6, 7, 9] {
        let before = w.sealed().len();
        seen.take();
        look(&mut r, &[all_of(9)]);
        let still = seen.take();
        w.seal(sealed);
        look(&mut r, &[all_of(9)]);
        let (opens, indexes, listings) = seen.take();
        let new = (w.sealed().len() - before) as u64;
        assert_eq!((indexes, listings), (new, 0));
        assert_eq!(opens, still.0 + 2 * new, "found under its second name");
        assert_eq!((still.1, still.2), (0, 0));
    }
}

/// Q-12696: a call that provably cannot need it is answered.
#[test]
fn a_vanished_segment_fails_only_the_calls_that_could_need_it() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let mut r = w.reader();
    assert_eq!(look(&mut r, &times_of(&w, all[3])).vanished, 0);
    let (needs, others) = (times_of(&w, all[3]), times_of(&w, all[5]));
    let between = needs[0].to + MINUTE / 2;
    remove(&w, &all[3..4]);
    for _ in 0..2 {
        let x = look(&mut r, &others);
        assert!(whole(&x) && !x.facts.is_empty());
        let got = look(&mut r, &needs);
        assert_eq!(got.complete, [false; 4]);
        assert!(got.facts.is_empty());
        // Both ranges in one call, each on its own.
        let one = [
            needs[1],
            others[1],
            Wanted {
                from: between,
                to: between,
                ..needs[1]
            },
        ];
        assert_eq!(look(&mut r, &one).complete, [false, true, true]);
        // Its index dropped from the caches, the summary still tells.
        r.caches.limit(0, PIECE);
        r.caches.trim();
    }
}

/// The summary chooses by whole seconds, an index to the nanosecond.
#[test]
fn a_chosen_segment_its_held_index_rules_out_is_not_opened() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let (mut r, seen) = watched(&mut w, SetAside::default());
    look(&mut r, &[all_of(9)]);
    let last = times_of(&w, all[3]).iter().map(|x| x.to).max().unwrap();
    let near = [Wanted {
        from: last + 1,
        to: last + 1_000,
        ..all_of(1)
    }];
    let chosen = r.caches.spans().unwrap().candidates(&near, None, None);
    assert_eq!(chosen, [3]);
    seen.take();
    let reads = look(&mut r, &[all_of(9)]).segments_read;
    let none = seen.take();
    for removed in [false, true] {
        if removed {
            // Its index, used by the call before, is not among the first to go.
            r.caches.limit(r.caches.bytes() / 2, PIECE);
            r.caches.trim();
            remove(&w, &all[3..4]);
        }
        let got = look(&mut r, &near);
        assert!(whole(&got) && got.facts.is_empty());
        assert_eq!((got.segments_read, got.vanished), (reads, 0));
        assert_eq!(seen.take(), none);
    }
}

/// Q-1066, Q-8100: nothing was taken from it, so only its gap counts, between the nearest that are there.
#[test]
fn a_vanished_segment_nothing_was_taken_from_is_a_gap_or_passed_over() {
    for interior in [true, false] {
        let mut w = Timed::new();
        w.seal(8);
        let all = w.sealed();
        let mut r = w.reader();
        look(&mut r, &[all_of(9)]);
        let gone = if interior { 3..5 } else { 0..2 };
        let needs = times_of(&w, all[gone.start]);
        let others = times_of(&w, all[6]);
        remove(&w, &all[gone]);
        assert!(whole(&look(&mut r, &others)), "not noticed yet");
        let got = look(&mut r, &needs);
        assert_eq!((whole(&got), got.vanished), (!interior, 1));
        assert_eq!(whole(&look(&mut r, &others)), !interior);
        assert!(got.facts.is_empty());
        let fresh = look(&mut w.reader(), &needs);
        assert_eq!((fresh.complete, fresh.facts), (got.complete, got.facts));
    }
}

/// Q-11921: the caller serves positions of its generation, so only the gap it leaves counts.
#[test]
fn a_vanished_segment_facts_were_taken_from_is_forgotten_once_its_positions_are_served() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let needs = times_of(&w, all[3]);
    let through = w.sequences(all[3]).1;
    let mut walks = w.reader();
    walks.caches.spans_off();
    let mut readers = [w.reader(), walks];
    for r in &mut readers {
        assert!(!look(r, &needs).facts.is_empty());
    }
    remove(&w, &all[3..4]);
    for r in &mut readers {
        assert_eq!(look(r, &needs).complete, [false; 4]);
        r.serve_through(&[(0, through - 1)].into());
        assert_eq!(look(r, &needs).complete, [false; 4], "one is not served");
        r.serve_through(&[(0, through)].into());
        let got = look(r, &needs);
        assert!(whole(&got) && got.facts.is_empty());
    }
}

/// The mark is that of a time when its segment was in use; the segment has been sealed since, and is the last slot.
#[test]
fn the_marks_own_segment_gone_leaves_every_range_incomplete() {
    let mut w = Timed::new();
    w.seal_in(4, 1);
    for _ in 0..20 {
        w.advance(1);
    }
    let old = w.fs.read(&w.path_of(MARK)).unwrap();
    let named = w.mark().file_id;
    w.seal_in(6, 1);
    let all = w.sealed();
    let at = all.iter().position(|n| n.file_id == named).unwrap();
    let elsewhere = times_of(&w, all[1]);
    let (mut r, seen) = watched(&mut w, SetAside::default());
    *seen.mark.lock().unwrap() = Some(old.clone());
    assert!(whole(&look(&mut r, &elsewhere)));
    let spans = r.caches.spans().unwrap();
    assert_eq!(spans.name(spans.slots() - 1), Some(all[at]));
    remove(&w, &all[at..=at]);
    let (mut walks, also) = watched(&mut w, SetAside::default());
    *also.mark.lock().unwrap() = Some(old);
    walks.caches.spans_off();
    for r in [&mut r, &mut walks] {
        assert_eq!(look(r, &elsewhere).complete, [false; 4]);
    }
}

#[test]
fn a_seal_between_the_mark_read_and_the_probe_serves_nothing_above_the_mark() {
    let mut w = Timed::new();
    w.seal_in(4, 1);
    for _ in 0..20 {
        w.advance(1);
    }
    let (mut old, seen) = watched(&mut w, SetAside::default());
    look(&mut old, &[all_of(9)]);
    let (mut fresh, also) = watched(&mut w, SetAside::default());
    let mark = w.fs.read(&w.path_of(MARK)).unwrap();
    let durable = w.durable();
    for s in [&seen, &also] {
        *s.mark.lock().unwrap() = Some(mark.clone());
    }
    w.seal_in(6, 1);
    let wanted = [all_of(1)];
    for r in [&mut old, &mut fresh] {
        let got = look(r, &wanted);
        assert!(whole(&got));
        assert_eq!(got.durable.sequence, durable);
        assert!(got.facts.iter().all(|f| f.position.sequence <= durable));
        assert_eq!(got.facts.len() as u64, durable.div_ceil(4));
        assert_eq!(
            (got.segments_read, got.segments_listed),
            (5, 4),
            "the mark's is read up to it"
        );
    }
    for s in [&seen, &also] {
        *s.mark.lock().unwrap() = None;
    }
    for r in [&mut old, &mut fresh] {
        let got = look(r, &wanted);
        assert!(whole(&got));
        assert_eq!(got.facts.len() as u64, w.durable().div_ceil(4));
    }
}

#[test]
fn a_listing_that_missed_a_restored_segment_above_the_mark_is_taken_again() {
    let mut w = Timed::new();
    w.seal(5);
    let all = w.sealed();
    let (mut w, aside) = restore(w, 1);
    let end = w.sequences(all[4]).1;
    for (at, listings) in [(0, 2), (2, 1), (4, 2)] {
        let (mut r, seen) = watched(&mut w, aside.clone());
        seen.hide(1, &all[at..=at]);
        let got = look(&mut r, &[all_of(1)]);
        assert!(whole(&got));
        assert_eq!(got.facts.len() as u64, end.div_ceil(4), "missed {at}");
        assert_eq!(seen.take().2, listings);
    }
}

#[test]
fn a_listing_that_missed_the_lowest_segment_is_taken_again() {
    let mut w = Timed::new();
    w.seal(5);
    let all = w.sealed();
    let (mut r, seen) = watched(&mut w, SetAside::default());
    seen.hide(1, &all[..1]);
    let got = look(&mut r, &[all_of(1)]);
    assert_eq!(got.facts.len() as u64, w.durable().div_ceil(4));
    assert_eq!(seen.take().2, 2);

    // Missed twice: not found, and listed again only when a segment was sealed since.
    let (mut r, seen) = watched(&mut w, SetAside::default());
    seen.hide(2, &all[..1]);
    let short = look(&mut r, &[all_of(1)]);
    assert!(whole(&short) && short.facts.len() < got.facts.len());
    assert_eq!(seen.take().2, 2);
    look(&mut r, &[all_of(1)]);
    assert_eq!(seen.take().2, 0);
    w.seal(6);
    let after = look(&mut r, &[all_of(1)]);
    assert_eq!(after.facts.len() as u64, w.durable().div_ceil(4));
    assert_ne!(
        after.vanished, short.vanished,
        "a pass before it may have missed facts"
    );

    // Truly gone, with no record: each later seal lists once.
    remove(&w, &all[..1]);
    let (mut r, seen) = watched(&mut w, SetAside::default());
    look(&mut r, &[all_of(1)]);
    assert_eq!(seen.take().2, 2);
    for (sealed, listings) in [(5, 0), (6, 1), (6, 0)] {
        w.seal(sealed);
        assert!(whole(&look(&mut r, &[all_of(1)])));
        assert_eq!(seen.take().2, listings);
    }
    // Recorded since: explained.
    record_released(&w.fs, &all[..1]);
    for (sealed, listings) in [(7, 0), (8, 0)] {
        w.seal(sealed);
        look(&mut r, &[all_of(1)]);
        assert_eq!(seen.take().2, listings);
    }
}

fn after(w: &World, n: SegmentName) -> Within {
    let sequence = w.sequences(n).1;
    Within {
        above: Some(Position {
            generation: n.generation,
            sequence,
        }),
        ..Within::default()
    }
}

/// Q-12937: found absent when it is chosen, a released segment is passed over and said to be.
#[test]
fn a_released_prefix_leaves_the_spans_and_the_caller_looks_up_again() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let mut r = w.reader();
    let wanted = [all_of(1)];
    assert_eq!(look(&mut r, &wanted).released, None);
    assert!(r.caches.stood.contains(&all[0].file_id));
    let bounded = after(&w, all[2]);
    let short = after(&w, all[1]);
    record_released(&w.fs, &all[..3]);
    let elsewhere = times_of(&w, all[6]);
    remove(&w, &all[..3]);
    assert_eq!(
        look(&mut r, &elsewhere).released,
        None,
        "none of it chosen, none held back"
    );
    let got = look(&mut r, &wanted);
    assert!(whole(&got));
    assert_eq!(got.released, r.manifest.released.as_ref().map(|p| p.record));
    assert!(got.released.is_some() && got.vanished == 0);
    let spans = r.caches.spans().unwrap();
    let live: Vec<_> = spans.present().filter_map(|k| spans.name(k)).collect();
    assert_eq!(live, all[3..]);
    assert!(
        all[..3]
            .iter()
            .all(|n| !r.caches.stood.contains(&n.file_id))
    );
    // Every later lookup whose bounds admit what was released says so, even one of other times.
    assert_eq!(look(&mut r, &elsewhere).released, got.released);
    let within = |r: &mut LogReader, within| r.lookup_within(&wanted, &NONE, within).unwrap();
    assert_eq!(within(&mut r, bounded).released, None);
    assert_eq!(within(&mut r, short).released, got.released);
    r.serve_through(&[(0, bounded.above.unwrap().sequence)].into());
    assert_eq!(look(&mut r, &wanted).released, None);
    let fresh = look(&mut w.reader(), &wanted);
    assert_eq!((&fresh.facts, fresh.released), (&got.facts, got.released));
}

/// A restored store releases segments of its own generation while the ones it was restored with stay below them.
#[test]
fn segments_released_above_the_restored_ones_leave_and_are_said() {
    let mut w = Timed::new();
    w.seal(3);
    let (mut w, aside) = restore(w, 1);
    w.seal(6);
    let all = w.sealed();
    let own = all.iter().position(|n| n.generation == 1).unwrap();
    let last = w.sequences(all[own + 1]).1;
    let committed = w
        .reader()
        .read_trailer(all[own])
        .unwrap()
        .1
        .last_commit_time;
    let mut standing = watched(&mut w, aside.clone()).0;
    let before = look(&mut standing, &[all_of(1)]);
    assert_eq!((whole(&before), before.released), (true, None));
    let gone = &all[own..own + 2];
    record_released_through(&w.fs, &[(gone[0], 0), (gone[1], last)]);
    remove(&w, gone);
    let got = standing.lookup(&[all_of(1)], &NONE);
    assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
    let mut walks = watched(&mut w, aside.clone()).0;
    walks.caches.spans_off();
    let fresh = watched(&mut w, aside).0;
    let mut facts = Vec::new();
    for mut r in [standing, fresh, walks] {
        for _ in 0..2 {
            let got = look(&mut r, &[all_of(1)]);
            assert!(whole(&got) && got.vanished == 0 && got.released.is_some());
            let as_of = r.position_at(committed, &NONE).unwrap();
            assert!(as_of.complete && as_of.position.is_some());
            assert_eq!(as_of.released, got.released);
            assert_eq!(r.position_at(i64::MAX, &NONE).unwrap().released, None);
        }
        r.serve_through(&[(1, last)].into());
        let got = look(&mut r, &[all_of(1)]);
        assert!(whole(&got) && got.released.is_none());
        assert_eq!(r.position_at(committed, &NONE).unwrap().released, None);
        facts.push(got.facts);
    }
    assert_eq!(facts[0], facts[1]);
    assert_eq!(facts[0], facts[2]);
}

/// What a caller serves of one generation says nothing of a later one, whose sequences begin again.
#[test]
fn positions_served_of_one_generation_do_not_answer_for_one_released_after_it() {
    let mut w = Timed::new();
    w.seal(3);
    let (mut w, _) = restore(w, 1);
    w.seal(8);
    let (mut w, aside) = restore(w, 2);
    w.seal(11);
    let all = w.sealed();
    let own = all.iter().position(|n| n.generation == 1).unwrap();
    let next = all.iter().position(|n| n.generation == 2).unwrap();
    let gone = &all[own..=next];
    let lasts: Vec<_> = gone.iter().map(|&n| (n, w.sequences(n).1)).collect();
    let (first, second) = (lasts[lasts.len() - 2].1, lasts[lasts.len() - 1].1);
    assert!(second < first);
    record_released_through(&w.fs, &lasts);
    remove(&w, gone);
    let mut walks = watched(&mut w, aside.clone()).0;
    walks.caches.spans_off();
    for mut r in [watched(&mut w, aside).0, walks] {
        r.serve_through(&[(1, first)].into());
        let got = look(&mut r, &[all_of(1)]);
        assert!(got.released.is_some());
        let above = Within {
            above: Some(Position {
                generation: 2,
                sequence: second,
            }),
            ..Within::default()
        };
        let got = r.lookup_within(&[all_of(1)], &NONE, above).unwrap();
        assert!(whole(&got) && got.released.is_none());
    }
}

/// A segment released after it was planned, and one released in its place among others already read, are `Released`.
#[test]
fn a_segment_released_once_planned_or_above_one_read_is_released() {
    let mut w = Timed::new();
    w.seal_in(8, 1);
    let all = w.sealed();
    let mut r = w.reader();
    let wanted = [all_of(1)];
    let (mut out, planned) = r.lookup_planned(&wanted, &NONE, Within::default()).unwrap();
    record_released(&w.fs, &all[..2]);
    remove(&w, &all[..2]);
    let ran = planned.run(&mut out);
    let got = r.finish_planned(&mut out, &planned, ran, &NONE);
    assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
    let spans = r.caches.spans().unwrap();
    assert_eq!(spans.present().next(), Some(2), "it left the summary");
    assert!(whole(&look(&mut r, &wanted)));

    record_released(&w.fs, &all[..4]);
    remove(&w, &all[3..4]);
    let got = r.lookup(&wanted, &NONE);
    assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
    assert!(whole(&look(&mut r, &wanted)));
}

#[test]
fn an_absent_id_at_an_extension_named_released_is_released() {
    let mut w = Timed::new();
    w.seal(3);
    let mut r = w.reader();
    let before = w.sealed().len();
    let elsewhere = [Wanted {
        from: i64::MAX - 1,
        ..all_of(1)
    }];
    look(&mut r, &elsewhere);
    w.seal(8);
    let all = w.sealed();
    record_released(&w.fs, &all[..before + 2]);
    remove(&w, &all[..before + 2]);
    let got = r.lookup(&elsewhere, &NONE);
    assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
    let got = look(&mut r, &elsewhere);
    assert!(whole(&got) && got.released.is_some());
    let got = look(&mut r, &[all_of(1)]);
    assert!(whole(&got));
    assert_eq!(got.facts, look(&mut w.reader(), &[all_of(1)]).facts);
}

/// L6, with the copies a push and a halving hold (Q-12940).
#[test]
fn spans_indexes_and_maps_stay_within_the_cache_bytes() {
    let (cap, spans) = (12_000, 1_500);
    let mut w = Timed::new();
    let (mut r, seen) = watched(&mut w, SetAside::default());
    r.caches.limit(cap, PIECE);
    r.caches.limit_spans(spans);
    let mut full = 0;
    for sealed in (2..150).step_by(3) {
        w.seal(sealed);
        let all = w.sealed();
        look(&mut r, &[all_of(9)]);
        assert!(whole(&look(&mut r, &times_of(&w, all[all.len() / 2]))));
        let (held, peak) = r.caches.held();
        assert!(held <= cap + spans && peak <= cap + spans, "{held} {peak}");
        let own = held - r.caches.bytes();
        assert!(own <= spans && r.caches.bytes() <= cap);
        full = full.max(peak);
    }
    assert!(full > cap, "the room is used: {full}");
    assert!(!r.caches.given_up);
    assert_eq!(seen.take().2, 1, "never built again");
    // The entries make way for the summary's changes.
    r.caches.limit(spans, PIECE);
    r.caches.trim();
    look(&mut r, &times_of(&w, w.sealed()[1]));
    for sealed in 151..170 {
        w.seal(sealed);
        look(&mut r, &[all_of(9)]);
        assert!(!r.caches.given_up);
    }
}

/// Q-12829.
#[test]
fn a_summary_given_up_falls_back_to_the_walk() {
    let mut w = Timed::new();
    w.seal(6);
    let (mut r, seen) = watched(&mut w, SetAside::default());
    r.caches.limit_spans(200);
    let all = w.sealed();
    let wanted = times_of(&w, all[2]);
    for n in 1..4 {
        let got = look(&mut r, &wanted);
        assert!(whole(&got));
        assert_eq!(got.facts.len(), facts_of(&w, &all[2..3]));
        assert_eq!(got.vanished, 1, "since it was given up");
        assert!(r.caches.given_up && r.caches.spans().is_none());
        assert_eq!(
            seen.take().2,
            if n == 1 { 2 } else { 1 },
            "each lookup lists"
        );
        assert!(r.estimate(&wanted).is_some());
    }
    // Under another stamp it is tried again.
    r.caches.limit_spans(100_000);
    let (mut w, _) = restore(w, 1);
    for listings in [1, 0] {
        let got = look(&mut r, &wanted);
        assert_eq!(got.facts.len(), facts_of(&w, &all[2..3]));
        assert_eq!(seen.take().2, listings);
        w.advance(1);
    }
}

#[test]
fn a_reset_or_a_restore_builds_the_summary_again() {
    let mut w = Timed::new();
    w.seal(4);
    let (mut r, seen) = watched(&mut w, SetAside::default());
    let wanted = [all_of(1)];
    look(&mut r, &wanted);
    assert_eq!(seen.take().2, 1);
    let mut m = w.mark();
    m.stamp.nonce += 1;
    *seen.mark.lock().unwrap() = Some(encode_mark_file([Some(m), None]).to_vec());
    for listings in [1, 0] {
        assert!(whole(&look(&mut r, &wanted)));
        assert_eq!(seen.take().2, listings);
    }
    *seen.mark.lock().unwrap() = None;
    let (mut w, _) = restore(w, 1);
    // The reader knows of no restore, so the new generation's base says nothing.
    look(&mut r, &wanted);
    assert_eq!(seen.take().2, 1);
    w.seal(7);
    let got = look(&mut r, &wanted);
    assert_eq!(seen.take().2, 0);
    assert_eq!(got.facts, look(&mut w.reader(), &wanted).facts);
}

/// The gap they leave cannot be noted, so neither may be forgotten.
#[test]
fn vanished_segments_beside_one_whose_trailer_was_damaged_since_stay_missed() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let mut r = w.reader();
    look(&mut r, &[all_of(9)]);
    let needs = [times_of(&w, all[3]), times_of(&w, all[4])];
    let path = w.path(all[2]);
    let bytes = w.fs.read(&path).unwrap();
    let at = decode_end_marker(&bytes[bytes.len() - END_MARKER_LEN..]).unwrap() as usize;
    w.fs.poke(
        &path,
        at + BLOCK_HEADER_LEN,
        &[!bytes[at + BLOCK_HEADER_LEN]],
    );
    remove(&w, &all[3..5]);
    for _ in 0..2 {
        for needs in &needs {
            assert_eq!(look(&mut r, needs).complete, [false; 4]);
        }
    }
}

/// Q-12827: chosen for every range while its index does not read, and by its index once it does.
#[test]
fn a_damaged_index_that_reads_again_gives_its_slot_back() {
    let mut w = Timed::new();
    w.seal(6);
    let all = w.sealed();
    for at in [0, 3, 5] {
        let one = times_of(&w, all[at]);
        let (path, offset, ..) = index_of(&w, all[at]);
        let byte = offset + BLOCK_HEADER_LEN;
        let good = w.fs.read(&path).unwrap()[byte];
        w.fs.poke(&path, byte, &[!good]);
        let (mut r, _) = watched(&mut w, SetAside::default());
        let none = [all_of(9)];
        let reads = |r: &mut LogReader, wanted: &[Wanted]| {
            let got = look(r, wanted);
            assert!(whole(&got));
            (got.segments_read, got.facts.len())
        };
        // The open segment, and the damaged one.
        assert_eq!(reads(&mut r, &none), (2, 0));
        assert_eq!(reads(&mut r, &one).1, facts_of(&w, &all[at..=at]));
        assert_eq!(r.estimate(&none), Some(0), "from its map");
        w.fs.poke(&path, byte, &[good]);
        assert_eq!(reads(&mut r, &none), (1, 0));
        assert_eq!(reads(&mut r, &one), (2, facts_of(&w, &all[at..=at])));
        assert!(r.caches.spans().unwrap().opaque().is_empty());
    }
}

/// Over many segments the indexes held are too few: the estimate is the summary's.
#[test]
fn an_estimate_answers_when_the_indexes_were_dropped() {
    let mut w = Timed::new();
    w.seal(30);
    let mut r = w.reader();
    assert_eq!(r.estimate(&[all_of(1)]), None);
    look(&mut r, &[all_of(9)]);
    let exact = r.estimate(&[all_of(1)]).unwrap();
    assert_eq!(exact, w.durable().div_ceil(4));
    r.caches.limit(1_000, PIECE);
    r.caches.trim();
    look(&mut r, &[all_of(9)]);
    let near = r.estimate(&[all_of(1)]).unwrap();
    assert!(near.abs_diff(exact) <= 1, "{near} {exact}");
    remove(&w, &w.sealed()[10..11]);
    look(&mut r, &[all_of(1)]);
    w.fs.fail_opens(Some(MARK));
    assert!(r.lookup(&[all_of(1)], &NONE).is_err());
    w.fs.fail_opens(None);
}

/// A lookup forgets a released segment only once it would choose it, and `position_at` asks the record itself.
#[test]
fn position_at_passes_over_a_released_prefix_no_lookup_met() {
    let mut w = Timed::new();
    w.seal(5);
    let all = w.sealed();
    let mut r = w.reader();
    look(&mut r, &[all_of(1)]);
    record_released(&w.fs, &all[..2]);
    remove(&w, &all[..2]);
    let found = r.position_at(i64::MAX, &NONE).unwrap();
    assert!(found.complete);
    assert_eq!(found.position, Some(found.durable));
}

/// Until the restored store's first write, its mark names no segment and every one lies above it.
#[test]
fn position_at_after_a_restore_is_in_the_restored_segments_before_a_write() {
    let mut w = Timed::new();
    w.seal(3);
    let (mut w, _) = restore(w, 1);
    assert_eq!(w.mark().file_id, 0);
    let last = w.reader().read_trailer(w.sealed()[2]).unwrap().1;
    let mut standing = w.reader();
    look(&mut standing, &[all_of(1)]);
    for mut r in [standing, w.reader()] {
        let got = r.position_at(i64::MAX, &NONE).unwrap();
        let at = got.position.map(|p| (p.generation, p.sequence));
        assert_eq!((at, got.complete), (Some((0, last.last_sequence)), true));
    }
}

#[test]
fn position_at_with_no_summary_lists_and_builds_none() {
    let mut w = Timed::new();
    w.seal(6);
    let (mut r, seen) = watched(&mut w, SetAside::default());
    seen.take();
    for _ in 0..2 {
        assert!(r.position_at(i64::MAX, &NONE).unwrap().complete);
        assert_eq!(seen.take().2, 1);
        assert!(r.caches.spans().is_none());
    }
    look(&mut r, &[all_of(1)]);
    w.seal(8);
    seen.take();
    let want = w.reader().position_at(i64::MIN, &NONE).unwrap();
    assert_eq!(r.position_at(i64::MIN, &NONE).unwrap(), want);
    assert_eq!(seen.take().2, 0, "the summary stands: by name");
    assert_eq!(r.caches.spans().unwrap().slots(), 8, "and is extended");
}

/// The time asked for lies in the segment that is gone, or before the lowest one that is not.
#[test]
fn position_at_past_a_segment_gone_is_never_an_earlier_one() {
    let mut w = Timed::new();
    w.seal(6);
    let all = w.sealed();
    let mut committed = |n| w.reader().read_trailer(n).unwrap().1.last_commit_time;
    let at = [all[3], all[0], all[5]].map(&mut committed);
    let mut readers = [9, 1].map(|series| {
        let mut r = w.reader();
        look(&mut r, &[all_of(series)]);
        r
    });
    assert_eq!(
        readers.each_ref().map(|r| r.caches.stood.is_empty()),
        [true, false]
    );
    remove(&w, &all[3..4]);
    for k in 0..4 {
        let r = &mut readers[k % 2];
        assert!(!r.position_at(at[0], &NONE).unwrap().complete);
        assert!(!r.position_at(at[1], &NONE).unwrap().complete);
        let above = r.position_at(at[2], &NONE).unwrap();
        assert!(above.complete && above.position.is_some());
    }
}

#[test]
fn position_at_says_what_was_released_below_its_answer_until_it_is_served() {
    let mut w = Timed::new();
    w.seal(5);
    let all = w.sealed();
    let mut standing = w.reader();
    look(&mut standing, &[all_of(1)]);
    let mut last = |n| w.reader().read_trailer(n).unwrap().1;
    let (in_it, above) = (last(all[1]), last(all[2]).last_commit_time);
    record_released(&w.fs, &all[..2]);
    remove(&w, &all[..2]);
    for mut r in [standing, w.reader()] {
        assert_eq!(r.position_at(above, &NONE).unwrap().released, None);
        for _ in 0..2 {
            let got = r.position_at(in_it.last_commit_time, &NONE).unwrap();
            assert!(got.complete && got.position.is_none());
            assert_eq!(got.released, r.manifest.released.as_ref().map(|p| p.record));
            assert!(got.released.is_some());
        }
        r.serve_through(&[(0, in_it.last_sequence)].into());
        let got = r.position_at(in_it.last_commit_time, &NONE).unwrap();
        assert!(got.complete && got.position.is_none() && got.released.is_none());
    }
}
