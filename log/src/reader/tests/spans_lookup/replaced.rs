//! What a lookup makes of a sealed segment that ends elsewhere than when the reader last knew it (Q-13152), and that
//! it takes no other for one.

use std::collections::HashMap;

use super::summary::{look, whole};
use super::*;
use crate::batch::SegmentIdentity;
use crate::reader::continuity::Judged;
use crate::reader::tests::continuity::record_lost;
use crate::reseal::plan;

/// Replaces sealed segment `n` by its plan without its last batch; that one's first and last sequence.
pub(super) fn drop_last(w: &World, n: SegmentName) -> (u64, u64) {
    drop_last_of(&w.fs, &w.path(n), n)
}

pub(in crate::reader::tests) fn drop_last_of(
    fs: &MemFs,
    path: &Path,
    n: SegmentName,
) -> (u64, u64) {
    let id = SegmentIdentity {
        store_id: [1; 16],
        file_id: n.file_id,
        generation: n.generation,
    };
    let old = fs.read(path).unwrap();
    let last = *plan(&old, &id, &HashMap::new())
        .unwrap()
        .batches
        .last()
        .unwrap();
    fs.poke(path, last.offset as usize, &[0; 64]);
    let old = fs.read(path).unwrap();
    let new = plan(&old, &id, &HashMap::new()).unwrap().bytes(&old);
    fs.remove_file(path).unwrap();
    let f = fs.open(path, OpenMode::CreateNew).unwrap();
    f.write_at(&new, 0).unwrap();
    (last.first_sequence, last.last_sequence)
}

/// One batch a minute of the one series: a time between two is in the segment's index and in none of its batches.
#[test]
fn a_segment_mapped_under_the_mark_is_not_read_again_once_sealed() {
    let mut w = Timed::new();
    w.series = 1;
    let (mut r, seen) = watched(&mut w, SetAside::default());
    let open = loop {
        let open = w.log.stats().open_file_id;
        w.advance(1);
        if open.is_some() && w.log.stats().open_file_id != open {
            break open;
        }
        look(&mut r, &[all_of(0)]);
    };
    while w.sealed().is_empty() {
        std::thread::yield_now();
    }
    let n = w.sealed()[0];
    assert_eq!(Some(n.file_id), open);
    let (_, start, index, _) = index_of(&w, n);
    let from = index.records[0].min_t + MINUTE / 2;
    let between = [Wanted {
        series_id: 0,
        from,
        to: from,
    }];
    *seen.reads.lock().unwrap() = Some(Vec::new());
    let got = look(&mut r, &between);
    assert!(whole(&got) && got.segments_read > 0);
    let reads = seen.reads.lock().unwrap().take().unwrap();
    let mut of = reads.iter().filter(|r| r.0 == n.to_string()).peekable();
    assert!(of.peek().is_some());
    assert!(
        of.all(|&(_, at, len)| at as usize + len <= HEADER_LEN || at as usize >= start),
        "{reads:?}"
    );
}

/// The opens, the index reads and all reads of segments of a first lookup and of two more like it: through the series
/// batches, whole, and by the walk.
#[test]
fn a_lookup_of_an_unchanged_store_opens_and_reads_the_same_the_second_time() {
    for (lists_off, walks, costs) in [
        (false, false, [(9, 6, 35), (5, 0, 3)]),
        (true, false, [(10, 6, 36), (6, 0, 24)]),
        (true, true, [(18, 6, 36), (5, 0, 24)]),
    ] {
        let mut w = Timed::new();
        w.seal_in(6, 1);
        let all = w.sealed();
        let (mut r, seen) = watched(&mut w, SetAside::default());
        if lists_off {
            r.caches.lists_off();
        }
        if walks {
            r.caches.spans_off();
        }
        *seen.reads.lock().unwrap() = Some(Vec::new());
        let needs = &times_of(&w, all[2])[..1];
        let got = [0; 3].map(|_| {
            let got = look(&mut r, needs);
            assert!(whole(&got) && !got.facts.is_empty());
            assert_eq!(got.segments_listed > 0, !lists_off);
            let (opens, indexes, _) = seen.take();
            let reads = seen.reads.lock().unwrap().replace(Vec::new()).unwrap();
            let of = |r: &&(String, _, _)| SegmentName::parse(&r.0).is_some();
            (opens, indexes, reads.iter().filter(of).count())
        });
        assert_eq!(got, [costs[0], costs[1], costs[1]], "{lists_off} {walks}");
    }
}

/// By the walk, which remembers each last sequence and each gap that recorded losses cover.
#[test]
fn the_end_of_a_replaced_segment_is_judged_again_without_a_summary() {
    let mut w = Timed::new();
    w.seal(4);
    let n = w.sealed()[1];
    let mut warm = w.reader();
    warm.caches.spans_off();
    let wanted = [all_of(1)];
    assert!(whole(&look(&mut warm, &wanted)));
    for _ in 0..2 {
        let (first, last) = drop_last(&w, n);
        for _ in 0..2 {
            assert!(!whole(&look(&mut warm, &wanted)));
            assert!(!whole(&look(&mut w.reader(), &wanted)));
        }
        record_lost(&w.fs, n.file_id, first, last);
        for _ in 0..2 {
            assert!(whole(&look(&mut warm, &wanted)));
        }
        assert!(matches!(
            warm.range_hole(&w.sealed(), None, &NONE),
            Ok(None::<Judged>)
        ));
    }
}

/// Ids of a mark's generation lie above every restored one (Q-268); a store whose ids do not has no summary, and none
/// of the ids between is tried for one.
#[test]
fn a_summary_given_up_for_ids_out_of_order_probes_none_of_them() {
    let mut w = Timed::new();
    w.seal(3);
    let last = *w.sealed().last().unwrap();
    let (mut w, aside) = restore(w, 1);
    w.advance(1);
    let bytes = w.fs.read(&w.path(last)).unwrap();
    for file_id in [w.mark().file_id + 1_000, w.mark().file_id + 2_000] {
        let n = SegmentName { file_id, ..last };
        let mut head = crate::header::FileHeader::decode(&bytes[..HEADER_LEN]).unwrap();
        head.file_id = file_id;
        let f = w.fs.open(&w.path(n), OpenMode::CreateNew).unwrap();
        f.write_at(&bytes, 0).unwrap();
        f.write_at(&head.encode(), 0).unwrap();
    }
    let (mut r, seen) = watched(&mut w, aside);
    look(&mut r, &[all_of(1)]);
    assert!(r.caches.given_up);
    let opens = seen.take().0;
    assert!(opens < 100, "{opens}");
}

/// Before the first commit of a restored store the mark names no segment: every one is before it (Q-13455).
#[test]
fn a_restored_store_before_its_first_commit_notices_a_dropped_tail() {
    let of_all = |k: usize| (k & 1 != 0, k & 2 != 0, k & 4 != 0);
    for (facts, (recorded, walks, lists_off)) in [100, 4, 1]
        .into_iter()
        .flat_map(|facts| (0..8).map(move |k| (facts, of_all(k))))
    {
        let what = format!("{facts}, recorded {recorded}, walks {walks}, lists off {lists_off}");
        let mut w = Timed::new();
        w.seal_in(4, facts);
        let (mut w, aside) = restore(w, 1);
        assert_eq!(w.mark().file_id, 0);
        let n = w.sealed()[1];
        let (mut warm, _) = watched(&mut w, aside.clone());
        if walks {
            warm.caches.spans_off();
        }
        if lists_off {
            warm.caches.lists_off();
        }
        let wanted = [all_of(1)];
        assert!(whole(&look(&mut warm, &wanted)), "{what}");
        let (first, last) = drop_last(&w, n);
        if recorded {
            record_lost(&w.fs, n.file_id, first, last);
        }
        let (mut new, _) = watched(&mut w, aside);
        let new = look(&mut new, &wanted);
        assert_eq!(whole(&new), recorded, "{what}");
        for _ in 0..2 {
            let got = look(&mut warm, &wanted);
            assert_eq!(whole(&got), recorded, "{what}");
            assert!(got.facts == new.facts, "{what}");
        }
    }
}

/// Reads through the series batches run apart from the reader, so that two of one segment may both have been planned
/// when it is replaced (Q-13455); and what the reader held of it may be gone by the time one ends.
#[test]
fn every_lookup_planned_before_a_segment_lost_its_tail_judges_its_new_end() {
    for (recorded, forgets) in [(false, false), (false, true), (true, false), (true, true)] {
        let what = format!("recorded {recorded}, forgets {forgets}");
        let mut w = Timed::new();
        w.seal_in(6, 1);
        let n = w.sealed()[2];
        let mut r = w.reader();
        let needs = &times_of(&w, n)[..1];
        assert!(whole(&look(&mut r, needs)), "{what}");
        let mut calls = [0; 2].map(|_| {
            let call = r.lookup_planned(needs, &NONE, Within::default());
            call.unwrap()
        });
        let dropped = [0; 4].map(|_| drop_last(&w, n));
        if recorded {
            record_lost(&w.fs, n.file_id, dropped[3].0, dropped[0].1);
        }
        let new = look(&mut w.reader(), needs);
        assert_eq!(whole(&new), recorded, "{what}");
        for (out, planned) in &mut calls {
            assert_eq!(planned.files(), [n.file_id], "{what}");
            if forgets {
                r.caches.drop_segment(n.file_id);
            }
            let ran = planned.run(out);
            r.finish_planned(out, planned, ran, &NONE).unwrap();
            assert_eq!(whole(out), recorded, "{what}");
            assert!(out.facts == new.facts, "{what}");
        }
        let after = look(&mut r, needs);
        assert_eq!(whole(&after), recorded, "{what}");
        assert!(after.facts == new.facts, "{what}");
    }
}

/// Each time without its last batch, and with damage in it that no index tells of.
#[test]
fn a_segment_replaced_at_every_open_is_planned_again_a_bounded_number_of_times() {
    let mut w = Timed::new();
    w.seal_in(4, 1);
    let n = w.sealed()[1];
    let (mut r, seen) = watched(&mut w, SetAside::default());
    r.caches.lists_off();
    let needs = [all_of(0)];
    let before = look(&mut r, &needs);
    assert!(whole(&before));
    let (fs, path, name) = (w.fs.clone(), w.path(n), n.to_string());
    let mut left = 16;
    *seen.at_open.0.lock().unwrap() = Some(Box::new(move |opened| {
        if opened == name && left > 0 {
            left -= 1;
            drop_last_of(&fs, &path, n);
            let id = SegmentIdentity {
                store_id: [1; 16],
                file_id: n.file_id,
                generation: n.generation,
            };
            let bytes = fs.read(&path).unwrap();
            let second = plan(&bytes, &id, &HashMap::new()).unwrap().batches[1];
            fs.poke(&path, second.offset as usize, &[0; 64]);
        }
    }));
    let got = look(&mut r, &needs);
    *seen.at_open.0.lock().unwrap() = None;
    assert!(!whole(&got));
    assert_eq!(got.segments_read - before.segments_read, 2);
}
