//! A follower whose last batches lay in a segment no longer there: it goes on only where recorded losses hold every
//! position up to the next segment present (Q-13146, Q-13147).

use super::*;
use crate::content::Item;
use crate::facts::FactRow;
use crate::reader::VoidCause;
use crate::writer::Log;

type Facts = BTreeMap<u64, FactRow>;

fn apply(facts: &mut Facts, events: &[ReadEvent]) {
    for e in events {
        match e {
            ReadEvent::Batch(b) => {
                let mut s = b.first.sequence;
                for item in &b.content.items {
                    if let Item::Fact(r) = item {
                        facts.insert(s, r.clone());
                    }
                    s += item.sequences();
                }
            }
            ReadEvent::Void { above, .. } => {
                facts.split_off(&(above.sequence + 1));
            }
            ReadEvent::Corruption { .. } | ReadEvent::Hole { .. } => {}
        }
    }
}

fn read_all(fs: &Arc<MemFs>) -> Facts {
    let mut facts = Facts::new();
    apply(&mut facts, &reader(fs, 91).refresh().unwrap().events);
    facts
}

/// A running store of at least five sealed segments, those segments and their spans.
pub(super) fn running() -> (Arc<MemFs>, Log, Vec<SegmentName>, Spans) {
    let (fs, log) = store(300);
    let all: Vec<_> = names(&fs).into_iter().filter(|n| n.sealed).collect();
    assert!(all.len() >= 5, "{all:?}");
    let spans = spans(&fs);
    (fs, log, all, spans)
}

/// A reader stopped at the first batch that holds `at` or a later position, and the facts it took.
fn stopped_at(fs: &Arc<MemFs>, id: u8, at: u64) -> (LogReader, Facts) {
    let (mut r, mut facts) = (reader(fs, id), Facts::new());
    while r.view.taken.sequence < at {
        apply(&mut facts, &r.refresh_some(1).unwrap().0.events);
    }
    (r, facts)
}

pub(super) fn take_away(fs: &MemFs, gone: &[SegmentName]) {
    for &n in gone {
        fs.remove_file(&segment_path(n)).unwrap();
    }
}

fn voids(events: &[ReadEvent]) -> Vec<(u64, VoidCause)> {
    events
        .iter()
        .filter_map(|e| match e {
            ReadEvent::Void { above, cause } => Some((above.sequence, *cause)),
            _ => None,
        })
        .collect()
}

fn missing(r: &mut LogReader, file_id: u64, what: &str) {
    for _ in 0..2 {
        let got = r.refresh();
        assert!(
            matches!(got, Err(ReaderError::SegmentMissing { file_id: f }) if f == file_id),
            "{what}: {:?}",
            got.map(|u| holes(&u.events))
        );
    }
}

#[test]
fn a_follower_inside_a_segment_taken_away_goes_on_where_losses_cover_it() {
    let (fs, log, all, spans) = running();
    let gone = all[2];
    let (first, last) = spans[&gone.file_id];
    let mut followers: Vec<_> = [first, (first + last) / 2, last]
        .into_iter()
        .zip(40..)
        .map(|(at, id)| stopped_at(&fs, id, at))
        .collect();
    // One that remembers no batch of an earlier segment, and began inside this one.
    let mut seeded = reader(&fs, 43);
    let after = followers[0].0.view.taken;
    assert!(seeded.start_after(after).unwrap());
    let mut taken = followers[0].1.clone();
    apply(&mut taken, &seeded.refresh_some(1).unwrap().0.events);
    assert_eq!(seeded.view.recent.len(), 1);
    followers.push((seeded, taken));
    take_away(&fs, &[gone]);
    record_lost(&fs, gone.file_id, first, last);
    for (i, (r, facts)) in followers.iter_mut().enumerate() {
        let u = r.refresh().unwrap();
        let above = if i == 3 { after.sequence } else { first - 1 };
        assert_eq!(voids(&u.events), [(above, VoidCause::Rewritten)], "{i}");
        assert!(holes(&u.events).is_empty(), "{i}");
        apply(facts, &u.events);
        assert!(r.refresh().unwrap().events.is_empty(), "{i}");
    }
    for k in 300..330 {
        let items = (0..20).map(|i| fact(i, k, k as u64)).collect();
        log.submit(items).unwrap().wait().unwrap();
    }
    let whole = read_all(&fs);
    for (i, (r, mut facts)) in followers.into_iter().enumerate() {
        let mut r = r;
        apply(&mut facts, &r.refresh().unwrap().events);
        if i == 3 {
            // It took these before it was seeded, and nothing voids them.
            facts.retain(|&s, _| s < first || s > last);
        }
        assert!(facts == whole, "{i}: {} of {}", facts.len(), whole.len());
    }
    log.shutdown().unwrap();
}

#[test]
fn a_segment_taken_away_that_no_loss_covers_is_segment_missing() {
    let (fs, all, spans) = stopped();
    let gone = all[2];
    let (mut r, _) = stopped_at(&fs, 40, spans[&gone.file_id].0);
    take_away(&fs, &[gone]);
    missing(&mut r, gone.file_id, "no loss");
    let (first, last) = spans[&all[1].file_id];
    record_lost(&fs, all[1].file_id, first, last);
    missing(&mut r, gone.file_id, "another segment's loss");
}

#[test]
fn a_segment_taken_away_that_losses_cover_only_in_part_is_segment_missing() {
    for (short_first, short_last) in [(1, 0), (0, 1)] {
        let (fs, all, spans) = stopped();
        let gone = all[2];
        let (first, last) = spans[&gone.file_id];
        let (mut r, _) = stopped_at(&fs, 40, (first + last) / 2);
        // Its last batch lies wholly above the first position, so only the header's base tells that one was lost.
        let mut seeded = reader(&fs, 41);
        assert!(seeded.start_after(r.view.taken).unwrap());
        seeded.refresh_some(1).unwrap();
        take_away(&fs, &[gone]);
        record_lost(&fs, gone.file_id, first + short_first, last - short_last);
        for r in [&mut r, &mut seeded] {
            missing(r, gone.file_id, &format!("{short_first} {short_last}"));
        }
        record_lost(&fs, gone.file_id, first, last);
        for mut r in [r, seeded] {
            let u = r.refresh().unwrap();
            assert_eq!(voids(&u.events).len(), 1, "it goes on once covered");
        }
    }
}

#[test]
fn two_adjacent_segments_taken_away_under_losses_are_passed_over() {
    for inside in [1, 2] {
        let (fs, all, spans) = stopped();
        let at = spans[&all[inside].file_id].0;
        let (mut r, mut facts) = stopped_at(&fs, 40, at);
        let (mut part, _) = stopped_at(&fs, 41, at);
        take_away(&fs, &all[1..3]);
        let (first, last) = spans[&all[1].file_id];
        record_lost(&fs, all[1].file_id, first, last);
        missing(&mut part, all[inside].file_id, "one of two covered");
        let (first, last) = spans[&all[2].file_id];
        record_lost(&fs, all[2].file_id, first, last);
        for _ in 0..2 {
            let u = r.refresh().unwrap();
            assert!(holes(&u.events).is_empty(), "{inside}");
            apply(&mut facts, &u.events);
        }
        assert!(facts == read_all(&fs), "{inside}");
    }
}

#[test]
fn two_segments_taken_away_with_one_between_are_passed_over() {
    for recorded_first in [1, 3] {
        let (fs, all, spans) = stopped();
        let (mut r, mut facts) = stopped_at(&fs, 40, spans[&all[3].file_id].0);
        assert!(r.view.recent[0].file_id <= all[1].file_id);
        take_away(&fs, &[all[1], all[3]]);
        let record = |k: usize| {
            let (first, last) = spans[&all[k].file_id];
            record_lost(&fs, all[k].file_id, first, last);
        };
        record(recorded_first);
        missing(&mut r, all[3].file_id, "one of two covered");
        record(4 - recorded_first);
        let u = r.refresh().unwrap();
        let above = spans[&all[1].file_id].0 - 1;
        assert_eq!(voids(&u.events), [(above, VoidCause::Rewritten)]);
        assert!(holes(&u.events).is_empty());
        apply(&mut facts, &u.events);
        assert!(r.refresh().unwrap().events.is_empty());
        assert!(facts == read_all(&fs));
    }
}

#[test]
fn the_lower_of_two_segments_taken_away_is_judged_from_its_first_position() {
    let (fs, all, spans) = stopped();
    let [(first, last), upper] = [1, 2].map(|i: usize| spans[&all[i].file_id]);
    let mut r = reader(&fs, 40);
    let after = Position {
        generation: 0,
        sequence: (first + last) / 2,
    };
    assert!(r.start_after(after).unwrap());
    while r.view.taken.sequence < upper.0 {
        r.refresh_some(1).unwrap();
    }
    let above = r.view.recent[0].first.sequence - 1;
    assert!((first..last).contains(&above));
    take_away(&fs, &all[1..3]);
    record_lost(&fs, all[1].file_id, above + 1, last);
    record_lost(&fs, all[2].file_id, upper.0, upper.1);
    missing(&mut r, all[2].file_id, "positions it did not take are gone");
    record_lost(&fs, all[1].file_id, first, above);
    let u = r.refresh().unwrap();
    assert_eq!(voids(&u.events), [(above, VoidCause::Rewritten)]);
    assert!(holes(&u.events).is_empty());
}

#[test]
fn a_loss_in_place_in_the_segment_before_leaves_its_whole_batches_to_be_read_again() {
    let (fs, all, spans) = stopped();
    let gone = all[2];
    let (first, last) = spans[&gone.file_id];
    let (mut r, mut facts) = stopped_at(&fs, 40, last);
    let hit = r.view.recent.len() - 40;
    let hit = r.view.recent.range(hit..).find(|f| f.segment == all[1]);
    let hit = *hit.unwrap();
    assert!(hit.last.sequence < first - 1);
    fs.poke(&segment_path(all[1]), hit.offset as usize + 20, &[0xA5; 8]);
    record_lost(&fs, hit.file_id, hit.first.sequence, hit.last.sequence);
    take_away(&fs, &[gone]);
    missing(&mut r, gone.file_id, "no loss for it");
    record_lost(&fs, gone.file_id, first, last);
    let u = r.refresh().unwrap();
    let above = hit.first.sequence - 1;
    assert_eq!(voids(&u.events), [(above, VoidCause::Rewritten)]);
    assert!(holes(&u.events).is_empty());
    apply(&mut facts, &u.events);
    assert!(facts == read_all(&fs));
}

#[test]
fn a_released_segment_that_losses_cover_is_still_released() {
    for released in [1, 3] {
        let (fs, all, spans) = stopped();
        list_sealed(&fs, &all);
        let gone = all[released - 1];
        let (mut r, _) = stopped_at(&fs, 40, spans[&gone.file_id].0);
        record_released(&fs, &all[..released]);
        for n in &all[..released] {
            let (first, last) = spans[&n.file_id];
            record_lost(&fs, n.file_id, first, last);
        }
        take_away(&fs, &all[..released]);
        for _ in 0..2 {
            let got = r.refresh();
            assert!(
                matches!(got, Err(ReaderError::Released { file_id, .. }) if file_id == gone.file_id),
                "{released}: {got:?}"
            );
        }
    }
}

#[test]
fn the_marks_own_segment_gone_is_segment_missing() {
    let (fs, _, _) = stopped();
    let mut r = reader(&fs, 40);
    r.refresh().unwrap();
    let own = *names(&fs)
        .iter()
        .find(|n| n.file_id == r.read_mark().unwrap().file_id)
        .unwrap();
    assert_eq!(r.view.recent.back().unwrap().file_id, own.file_id);
    r.drop_descriptors();
    take_away(&fs, &[own]);
    record_lost(&fs, own.file_id, 1, u64::MAX);
    missing(&mut r, own.file_id, "the mark's");
}

/// Q-13159.
#[test]
fn the_next_segment_present_is_found_past_the_limit_of_names() {
    let (fs, all, spans) = stopped();
    let at = spans[&all[1].file_id].0;
    let mut readers: Vec<_> = [2, 3]
        .map(|limit| {
            let (mut r, _) = stopped_at(&fs, 40, at);
            r.probe_limit = limit;
            r
        })
        .into();
    take_away(&fs, &all[1..4]);
    for gone in &all[1..4] {
        let (first, last) = spans[&gone.file_id];
        record_lost(&fs, gone.file_id, first, last);
    }
    // Two ids are absent before the next one present.
    for r in &mut readers {
        assert_eq!(voids(&r.refresh().unwrap().events).len(), 1);
    }
}
