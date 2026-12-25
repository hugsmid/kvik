//! The fold judged after a compacted file is recorded lost (Q-13718).

use std::collections::BTreeSet;

use super::super::lost::LostSeries;
use super::*;
use crate::durable::derived::state::{State, Times};
use crate::health::LossKind;

fn gen_of(series: u32, dt: i64, quality: u8, changed_at: u64) -> Gen {
    Gen {
        series,
        dt,
        quality,
        absent: false,
        future: false,
        changed_at,
        unsynced: false,
        kind: 0,
    }
}

fn folded(h: &[ReadBatch]) -> SeriesFold {
    let fold = SeriesFold::new(h.last().unwrap().last);
    for b in h {
        fold.batch(b);
    }
    fold
}

fn these(ids: &[u32]) -> LostSeries {
    LostSeries::These(ids.iter().copied().collect())
}

fn entry(fold: &SeriesFold, id: u32, h: &[ReadBatch]) -> SeriesEntry {
    let b = h.last().unwrap();
    let all = fold.entries(b.last, b.content.received_at).unwrap();
    *all.entries.iter().find(|e| e.series_id == id).unwrap()
}

/// `h` without the facts of `series` in `first..=last`: each keeps its position under an id nothing asks for.
fn without(
    h: &[ReadBatch],
    (first, last): (LogPos, LogPos),
    series: &BTreeSet<u32>,
) -> (Vec<ReadBatch>, BTreeSet<LogPos>) {
    let (mut left, mut gone) = (h.to_vec(), BTreeSet::new());
    for b in &mut left {
        let mut p = b.first;
        for i in &mut b.content.items {
            let at = p;
            p.sequence += i.sequences();
            if let Item::Fact(f) = i
                && (first..=last).contains(&at)
                && series.contains(&f.series_id)
            {
                f.series_id = 99;
                gone.insert(at);
            }
        }
    }
    (left, gone)
}

/// Series 1 and 3 (versioned): facts below, in and above a lost file, then one later than all of them.
#[test]
fn a_series_of_a_lost_file_is_unsure_until_a_later_fact() {
    for id in [1, 3] {
        let facts = [(0, 3), (5, 3), (-5, 3)];
        let gens: Vec<_> = facts.map(|(dt, q)| vec![gen_of(id, dt, q, 1)]).into();
        let mut h = history(&gens);
        // The second fact, ahead when it came, has fallen due.
        h.last_mut().unwrap().content.received_at = T0 + 20 * S;
        let fold = folded(&h);
        let before = entry(&fold, id, &h);
        assert!(!before.candidate_unsure && before.counts.is_some());
        assert_eq!(before.candidate.map(|c| c.t), before.latest_t);
        let file = recorded(h[2].first, h[2].last);
        fold.hold().judge(&these(&[id]), &file);
        let e = entry(&fold, id, &h);
        assert_eq!((e.candidate, e.candidate_unsure), (None, true));
        assert_eq!((e.pending, e.pending_more), (None, false));
        // Upper bounds, without the counts a start continues.
        assert_eq!(e.latest_t, before.latest_t);
        assert_eq!(e.fact_count, before.fact_count);
        assert_eq!(e.counts, None);
        // At the latest `t` nothing says that no fact in force was left there; above it the next is the live one.
        for (t, unsure) in [(0, true), (1, false)] {
            let fold = folded(&h);
            fold.hold().judge(&these(&[id]), &file);
            let mut next = h.last().unwrap().clone();
            next.first = at(next.last.sequence + 1);
            next.last = next.first;
            next.content.first_sequence = next.first.sequence;
            next.content.received_at = T0 + 60 * S;
            let Item::Fact(f) = &mut next.content.items[0] else {
                panic!("a fact");
            };
            f.t = before.latest_t.unwrap() + t;
            lock(&fold.fold).synced = next.last;
            fold.batch(&next);
            let e = entry(&fold, id, std::slice::from_ref(&next));
            assert_eq!(e.candidate_unsure, unsure, "series {id}, {t}");
            assert_eq!(e.candidate.map(|c| c.position), Some(next.first));
        }
    }
}

/// The file held the version that outranked another at the same `t`, itself the candidate elsewhere in the log.
#[test]
fn a_candidate_outside_the_lost_file_goes_with_it_too() {
    // The first fact, bad, was corrected by the second, in the lost file; the third is the candidate, outside it.
    let h = versioned(&[&[(9, 0, 2)], &[(8, 3, 3)], &[(6, 3, 1)]]);
    let fold = folded(&h);
    fold.hold()
        .judge(&these(&[3]), &recorded(h[2].first, h[2].last));
    let e = entry(&fold, 3, &h);
    assert_eq!((e.candidate, e.candidate_unsure), (None, true));
}

#[test]
fn a_lost_file_of_a_series_with_facts_ahead_leaves_none_named_and_says_more_may_exist() {
    for ahead in [&[20i64][..], &[20, 25], &[20, 22, 25]] {
        let gens = ahead.iter().map(|&dt| gen_of(1, dt, 3, 0)).collect();
        let h = history(&[vec![gen_of(1, 0, 3, 0)], gens]);
        let fold = folded(&h);
        assert!(entry(&fold, 1, &h).pending.is_some());
        fold.hold()
            .judge(&these(&[1]), &recorded(h[2].first, h[2].last));
        let e = entry(&fold, 1, &h);
        assert_eq!((e.pending, e.pending_more), (None, true));
        assert_eq!((e.candidate, e.candidate_unsure), (None, true));
    }
}

#[test]
fn a_loss_judges_the_series_of_the_file_and_no_other() {
    let h = history(&[vec![
        gen_of(1, 0, 3, 0),
        gen_of(2, 0, 3, 0),
        gen_of(4, 0, 3, 0),
    ]]);
    let file = recorded(h[1].first, h[1].last);
    let not = |ids: &[u32]| LostSeries::Not(ids.iter().copied().collect());
    for (series, judged) in [
        (these(&[2]), [false, true, false]),
        (these(&[]), [false; 3]),
        (not(&[2]), [true, false, true]),
        (not(&[]), [true; 3]),
    ] {
        let fold = folded(&h);
        fold.hold().judge(&series, &file);
        let got = [1, 2, 4].map(|id| entry(&fold, id, &h).candidate_unsure);
        assert_eq!(got, judged, "{series:?}");
    }
}

/// The entries and the losses they count change under one lock: never one without the other.
#[test]
fn a_held_fold_gives_no_entries() {
    let h = history(&[vec![gen_of(1, 0, 3, 0)], vec![gen_of(1, 0, 3, 0)]]);
    let last = h.last().unwrap().last;
    let start = recorded(h[0].first, h[0].first);
    let fold = SeriesFold::new(last);
    fold.recorded(std::slice::from_ref(&start));
    lock(&fold.fold).recorded.clear();
    for b in &h {
        fold.batch(b);
    }
    let lost = || fold.entries(last, T0).unwrap().lost.unwrap().len();
    assert_eq!(lost(), 1, "the start's");
    {
        let held = fold.hold();
        assert_eq!(fold.entries(last, T0), None);
        assert!(held.counts(start.first) && !held.counts((0, h[1].first.sequence)));
    }
    assert_eq!(lost(), 1, "released, nothing recorded");
    assert!(!fold.take_judged());
    let held = fold.hold();
    held.judge(&these(&[1]), &recorded(h[1].first, h[1].last));
    assert_eq!(lost(), 2);
    assert!(fold.take_judged() && !fold.take_judged(), "asked once");
    assert!(fold.hold().counts((0, h[1].first.sequence)));
    // A marker that failed: nothing is counted, and the directories are written again.
    fold.hold().unrecorded();
    assert_eq!(lost(), 2);
    assert!(fold.take_judged());
}

/// Between the judging and the release the fold takes batches and gives no entries. The times found join those of the
/// facts taken meanwhile; without any found, the bounds do.
#[test]
fn facts_folded_while_a_loss_is_judged_are_not_forgotten() {
    let gens: Vec<_> = [9, 0, 2].map(|dt| vec![gen_of(1, dt, 3, 0)]).into();
    let h = history(&gens);
    let last = h[3].last;
    let t = |k: usize| {
        let Item::Fact(f) = &h[k].content.items[0] else {
            panic!("a fact");
        };
        Some(f.t)
    };
    assert!(t(2) < t(3) && t(3) < t(1));
    let times = |of| Times {
        latest: of,
        reference: of,
    };
    for (found, now) in [
        (Some(times(t(2))), t(3)),
        (Some(times(None)), t(3)),
        (Some(times(t(1))), t(1)),
        (None, t(1)),
    ] {
        let fold = SeriesFold::new(last);
        h[..3].iter().for_each(|b| fold.batch(b));
        let mut judged = fold
            .hold()
            .judge(&these(&[1]), &recorded(h[1].first, h[1].last));
        assert_eq!(judged.bounds()[&1], times(t(1)));
        fold.batch(&h[3]);
        assert_eq!(fold.entries(last, T0), None);
        if let Some(found) = found {
            judged.found(1, found);
        }
        drop(judged);
        let e = entry(&fold, 1, &h);
        assert_eq!((e.latest_t, e.lateness_reference), (now, now));
        assert_eq!((e.fact_count, e.candidate_unsure), (3, true));
        assert!(fold.take_judged());
    }
}

#[test]
fn a_loss_above_what_the_fold_took_stops_it() {
    let h = history(&vec![vec![gen_of(1, 0, 3, 0)]; 4]);
    let last = h.last().unwrap().last;
    for (synced, whole) in [(h[2].last, true), (h[1].last, false)] {
        // The last two batches wait above the mark known; the mark has passed them, or not.
        let fold = SeriesFold::new(h[1].last);
        for b in &h {
            fold.batch(b);
        }
        fold.follow(move || synced);
        fold.hold()
            .judge(&these(&[1]), &recorded(h[1].first, h[2].last));
        assert_eq!(fold.broken(), !whole, "{synced:?}");
        assert_eq!(fold.entries(last, T0).is_some(), whole, "{synced:?}");
    }
}

/// Q-12631, Q-12661: only the ranges of the start are passed over.
#[test]
fn a_loss_judged_in_the_run_is_not_one_the_start_knew() {
    let h = history(&vec![vec![gen_of(1, 0, 3, 0)]; 10]);
    let latch = Arc::new(Latch::default());
    let fold = folded(&h);
    fold.watch_losses(latch.clone(), &[]);
    fold.hold()
        .judge(&these(&[1]), &recorded(h[2].first, h[2].last));
    assert!(!fold.broken());
    let found = found(&h, 2, 200);
    latch.note(&found);
    assert!(latch.found().iter().any(|l| l.kind == LossKind::DataLost));
    assert!(fold.broken());
}

/// A lost file: a range of positions, and some of the series.
fn files() -> impl Strategy<Value = (prop::sample::Index, prop::sample::Index, BTreeSet<u32>)> {
    let ids = prop::collection::btree_set(1u32..=4, 1..4);
    (
        any::<prop::sample::Index>(),
        any::<prop::sample::Index>(),
        ids,
    )
}

proptest! {
    /// Against an index that never had the lost facts: no entry names one of them, and what an entry of a lost file
    /// says for sure, after any number of later facts, is so without them; the other series are as they were.
    #[test]
    fn a_fold_judged_after_a_loss_never_names_a_lost_position_and_a_sure_candidate_is_the_live_fact(
        h in histories(),
        files in prop::collection::vec(files(), 1..3),
        cut in any::<prop::sample::Index>(),
        continued in any::<bool>(),
        later in 0i64..60,
    ) {
        let h = history(&h);
        let last = h.last().unwrap().last;
        let cut = cut.index(h.len());
        let mut fold = SeriesFold::new(last);
        for b in &h[..=cut] {
            fold.batch(b);
        }
        if continued {
            let e = fold.entries(h[cut].last, h[cut].content.received_at).unwrap();
            fold = SeriesFold::new(last);
            fold.seed(e.through, e.judged_at, &e.entries);
            for b in &h[..=cut] {
                fold.batch(b);
            }
        }
        let (mut left, mut gone, mut judged) = (h.clone(), BTreeSet::new(), BTreeSet::new());
        for (a, z, series) in files {
            let (a, z) = (a.index(cut + 1), z.index(cut + 1));
            let range = (h[a.min(z)].first, h[a.max(z)].last);
            fold.hold().judge(&LostSeries::These(series.clone()), &recorded(range.0, range.1));
            let (l, g) = without(&left, range, &series);
            left = l;
            gone.extend(g);
            judged.extend(series);
        }
        // A series first met after the loss owes the file nothing.
        judged.retain(|&id| index_of(&h, h[cut].last).series_facts(id).count() > 0);
        for b in &h[cut + 1..] {
            fold.batch(b);
        }
        let written = h.last().unwrap().content.received_at + later * S;
        let got = fold.entries(last, written).unwrap();
        let index = index_of(&left, last);
        let full = index_of(&h, last);
        for e in &got.entries {
            let id = e.series_id;
            let named = [e.candidate.map(|c| c.position), e.pending.map(|p| p.position)];
            prop_assert!(!named.iter().flatten().any(|p| gone.contains(p)), "series {}", id);
            check_live(e, &index, got.judged_at);
            prop_assert_eq!(e.counts.is_none(), judged.contains(&id));
            prop_assert_eq!(e.latest_t, full.latest_t(id));
            prop_assert_eq!(e.fact_count, full.series_facts(id).count() as u64);
        }
        let facts = (1..=4).filter(|id| full.series_facts(*id).count() > 0);
        prop_assert_eq!(got.entries.len(), facts.count(), "every series keeps an entry");
    }
}

/// The state's own bounds: a series with no fact is not made sure by the loss.
#[test]
fn a_state_with_no_fact_is_judged_unsure() {
    let mut s = State::default();
    s.judge_lost(0, false);
    let e = s.entry(1, true);
    assert!(e.candidate_unsure && !e.pending_more && e.counts.is_none());
}
