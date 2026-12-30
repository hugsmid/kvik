//! What a read of ranges makes of a segment that lost its end, and of the bottom of the log (Q-7517, Q-13020).

use super::*;
use crate::header::HEADER_LEN;
use crate::reader::LookupHole;

/// Whether every range was whole, the hole named and the count of facts.
type Looked = (bool, Option<(u64, u64, u64)>, usize);

/// What every way of looking up finds: through the summary, by the walk, and by a reader that looked up before the
/// harm.
fn looks(live: &mut LogReader, fs: &Arc<MemFs>) -> Vec<Looked> {
    looks_with(live, fs, &|_, _, _| false)
}

/// As [`looks`], by a caller that holds the regions `lost` names lost.
fn looks_with(
    live: &mut LogReader,
    fs: &Arc<MemFs>,
    lost: &dyn Fn(u64, u64, u64) -> bool,
) -> Vec<Looked> {
    let mut walks = reader(fs, 61);
    walks.caches.spans_off();
    let mut fresh = reader(fs, 62);
    let told = |h: LookupHole| (h.file_id, h.first.sequence, h.last.sequence);
    let mut out = Vec::new();
    for r in [live, &mut walks, &mut fresh] {
        for _ in 0..2 {
            let got = r.lookup(&wanted(), lost).unwrap();
            let whole = got.complete.iter().all(|&c| c);
            assert!(whole || got.complete.iter().all(|&c| !c));
            out.push((whole, got.hole.map(told), got.facts.len()));
        }
    }
    out.dedup();
    out
}

/// The offset and positions of the last batch of segment `file_id`.
fn last_batch(fs: &Arc<MemFs>, file_id: u64) -> (u64, u64, u64) {
    let events = reader(fs, 63).refresh().unwrap().events;
    let of = events.iter().rev().find_map(|e| match e {
        ReadEvent::Batch(b) if b.file_id == file_id => {
            Some((b.offset, b.first.sequence, b.last.sequence))
        }
        _ => None,
    });
    of.unwrap()
}

fn live(fs: &Arc<MemFs>) -> LogReader {
    let mut r = reader(fs, 60);
    assert!(complete(&mut r));
    r
}

fn cut(fs: &MemFs, n: SegmentName, len: u64) {
    let f = fs.open(&segment_path(n), OpenMode::ReadWrite).unwrap();
    f.set_len(len).unwrap();
}

#[test]
fn a_truncated_segment_is_whole_but_for_its_recorded_tail() {
    let (fs, all, _) = stopped();
    let mut live = live(&fs);
    let (at, first, last) = last_batch(&fs, all[2].file_id);
    let before = live.lookup(&wanted(), &|_, _, _| false).unwrap().facts;
    let kept = before
        .iter()
        .filter(|f| !(first..=last).contains(&f.position.sequence));
    let kept = kept.count();
    cut(&fs, all[2], at);
    let hole = Some((all[3].file_id, first, last));
    assert_eq!(looks(&mut live, &fs), [(false, hole, kept)]);
    record_lost(&fs, all[2].file_id, first, last);
    assert_eq!(looks(&mut live, &fs), [(true, None, kept)]);
}

/// The caller's loss of the damaged end holds the positions of the segment gone above it too (Q-951, Q-12742).
#[test]
fn a_hole_after_a_region_held_lost_is_named_and_leaves_history_whole() {
    let (fs, all, spans) = stopped();
    let damaged = all[2].file_id;
    let (at, first, _) = last_batch(&fs, damaged);
    let mut live = live(&fs);
    let path = segment_path(all[2]);
    let len = fs.read(&path).unwrap().len();
    fs.poke(&path, at as usize + 8, &[0xa5; 8]);
    // The seal is not where the file ends, so that only a scan finds it.
    cut(&fs, all[2], len as u64 + 4_096);
    fs.remove_file(&segment_path(all[3])).unwrap();
    let hole = Some((all[4].file_id, first, spans[&all[3].file_id].1));
    for (whole, met, _) in looks(&mut live, &fs) {
        assert_eq!((whole, met), (false, hole));
    }
    for (whole, met, _) in looks_with(&mut reader(&fs, 69), &fs, &|f, _, _| f == damaged) {
        assert_eq!((whole, met), (true, hole));
    }
}

#[test]
fn a_bad_trailer_alone_leaves_history_whole() {
    let (fs, all, _) = stopped();
    let mut live = live(&fs);
    let facts = live
        .lookup(&wanted(), &|_, _, _| false)
        .unwrap()
        .facts
        .len();
    let path = segment_path(all[2]);
    let len = fs.read(&path).unwrap().len();
    fs.poke(&path, len - 8, &[0xff; 8]);
    assert_eq!(looks(&mut live, &fs), [(true, None, facts)]);
}

#[test]
fn a_lookup_names_the_hole_it_met() {
    let (whole, all, spans) = stopped();
    for lowest in [false, true] {
        for zeroed in [false, true] {
            let fs = Arc::new(whole.snapshot());
            let mut live = live(&fs);
            let n = all[if lowest { 0 } else { 2 }];
            let path = segment_path(n);
            if zeroed {
                let len = fs.read(&path).unwrap().len();
                fs.poke(&path, HEADER_LEN, &vec![0; len - HEADER_LEN]);
            } else {
                fs.remove_file(&path).unwrap();
            }
            let (first, last) = spans[&n.file_id];
            for (whole, hole, _) in looks(&mut live, &fs) {
                assert!(!whole, "{lowest} {zeroed}");
                assert_eq!(
                    hole,
                    Some((n.file_id + 1, first, last)),
                    "{lowest} {zeroed}"
                );
            }
            record_lost(&fs, n.file_id, first, last);
            assert!(complete(&mut reader(&fs, 64)));
            // One that took facts from a segment that is gone goes on missing it (Q-1066).
            assert_eq!(complete(&mut live), zeroed);
        }
    }
}

/// The gap that the record covers grows by the positions of the segment below it.
#[test]
fn a_segment_zeroed_beside_a_recorded_gap_is_missed() {
    let (fs, all, spans) = stopped();
    let (first, last) = spans[&all[3].file_id];
    fs.remove_file(&segment_path(all[3])).unwrap();
    record_lost(&fs, all[3].file_id, first, last);
    let mut slots = live(&fs);
    let mut walks = reader(&fs, 70);
    walks.caches.spans_off();
    assert!(complete(&mut walks));
    let path = segment_path(all[2]);
    let len = fs.read(&path).unwrap().len();
    fs.poke(&path, HEADER_LEN, &vec![0; len - HEADER_LEN]);
    let hole = Some((all[4].file_id, spans[&all[2].file_id].0, last));
    for r in [&mut slots, &mut walks] {
        for (whole, met, _) in looks(r, &fs) {
            assert_eq!((whole, met), (false, hole));
        }
    }
}

#[test]
fn a_segment_put_back_after_it_was_zeroed_is_read_again() {
    let (fs, all, _) = stopped();
    let mut walks = reader(&fs, 65);
    walks.caches.spans_off();
    let (path, bytes) = (
        segment_path(all[2]),
        fs.read(&segment_path(all[2])).unwrap(),
    );
    fs.poke(&path, HEADER_LEN, &vec![0; bytes.len() - HEADER_LEN]);
    let mut slots = reader(&fs, 66);
    assert!(!complete(&mut walks) && !complete(&mut slots));
    fs.poke(&path, 0, &bytes);
    assert!(complete(&mut walks) && complete(&mut slots));
}

#[test]
fn a_released_prefix_is_no_hole() {
    let (fs, all, spans) = stopped();
    list_sealed(&fs, &all);
    record_released(&fs, &all[..2]);
    for &n in &all[..2] {
        fs.remove_file(&segment_path(n)).unwrap();
    }
    assert!(holes(&reader(&fs, 67).refresh().unwrap().events).is_empty());
    let looked = looks(&mut reader(&fs, 68), &fs);
    assert!(looked.iter().all(|l| l.0 && l.1.is_none()), "{looked:?}");
    // A segment gone above it is one, and the released positions are no part of it.
    fs.remove_file(&segment_path(all[2])).unwrap();
    let hole = (all[3].file_id, spans[&all[2].file_id].1);
    let met = holes(&reader(&fs, 67).refresh().unwrap().events);
    assert_eq!(met.iter().map(|h| (h.0, h.2)).collect::<Vec<_>>(), [hole]);
    for (whole, met, _) in looks(&mut reader(&fs, 68), &fs) {
        assert!(!whole);
        assert_eq!(met.map(|h| (h.0, h.2)), Some(hole));
    }
}
