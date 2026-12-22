//! A start over an open segment that is shorter than the offset of the durable mark (`spec.md` §3 Recovery rule 2,
//! `format.md` A.4, Q-13588, Q-13589), on the in-memory file system.

mod short_rig;

use std::collections::BTreeMap;

use kvik_log::FormatError;
use kvik_log::content::{BatchContent, Item};
use kvik_log::entries::{Entry, MarkState, Recovery};
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::mark::{MarkSlot, ResetStamp, encode_mark_file};
use kvik_log::reader::{LogReader, ReaderError, Wanted};
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::writer::{Clock, FoundLoss, StartRule};
use proptest::prelude::*;

use short_rig::*;

#[test]
fn a_commit_after_a_same_boot_start_over_a_segment_shorter_than_the_mark_goes_to_the_next_segment()
{
    let (mut r, n, p, b) = three_batches();
    let m = r.mark();
    let cut = b[2].offset + 8;
    r.cut(&p, cut);
    let report = r.open();
    assert_eq!(report.rule, StartRule::SameBoot);
    assert_eq!(report.losses, [expected_loss(Some(&b[1]), &m)]);
    r.lose(&report.losses[0]);
    // One entry with no tail moves the mark to the next segment before any commit (Q-13588).
    let entries = r.recovery_entries();
    assert!(
        matches!(&entries[..], [(f, e)] if *f == n.file_id + 1
            && (e.after, e.tail_bytes, e.readable_commits) == (m.last_sequence, 0, 0)),
        "{entries:?}"
    );
    assert_eq!(r.mark().file_id, n.file_id + 1);
    assert_eq!(r.mark().last_sequence, m.last_sequence + 1);

    r.write_facts(2);
    r.assert_no_fault();
    assert_eq!(r.acked.keys().last(), Some(&(m.last_sequence + 3)));
    assert_eq!(r.mark().file_id, n.file_id + 1);
    assert_eq!(r.fs.read(&p).unwrap().len() as u64, cut);
    assert_eq!(r.positions(), r.acked);

    r.seal();
    r.assert_no_fault();
    let (sealed, sp) = r.segment(n.file_id);
    assert!(sealed.sealed);
    let bytes = r.fs.read(&sp).unwrap();
    let scanned = scan(&bytes, &identity(&sealed), ScanLimit::End).unwrap();
    let seal = scanned.seal.as_ref().expect("a seal");
    assert_eq!(seal.start, b[1].end);
    assert!(seal.file_crc_matches(&bytes));
    r.shutdown();
    r.open();
    assert_eq!(r.positions(), r.acked);
    assert_eq!(r.records().len(), 1);
}

#[test]
fn a_start_seals_a_short_segment_after_its_last_kept_batch_without_a_commit() {
    let (mut r, n, p, b) = three_batches();
    r.cut(&p, b[1].end);
    let report = r.open();
    assert_eq!(report.to_seal, [n.file_id]);
    r.lose(&report.losses[0]);
    r.seal();
    r.assert_no_fault();
    let (sealed, sp) = r.segment(n.file_id);
    assert!(sealed.sealed);
    let bytes = r.fs.read(&sp).unwrap();
    let scanned = scan(&bytes, &identity(&sealed), ScanLimit::End).unwrap();
    let seal = scanned.seal.as_ref().expect("a seal");
    assert_eq!((seal.start, seal.trailer.batch_count), (b[1].end, 2));
    assert!(seal.file_crc_matches(&bytes));
    r.write_facts(1);
    r.shutdown();
    let again = r.open();
    assert_eq!(r.positions(), r.acked);
    assert!(again.losses.iter().all(|l| l.recorded));
    assert_eq!(r.records().len(), 1);
}

#[test]
fn a_short_segment_with_no_whole_batch_left_takes_no_batch_and_is_not_sealed() {
    for inside in [0, 40] {
        let (mut r, n, p, b) = three_batches();
        let m = r.mark();
        r.cut(&p, HEADER + inside);
        assert!(HEADER + inside < b[0].end);
        let report = r.open();
        assert_eq!(report.losses, [expected_loss(None, &m)]);
        r.lose(&report.losses[0]);
        r.pass_seal_interval();
        r.write_facts(2);
        r.pass_seal_interval();
        r.seal();
        r.assert_no_fault();
        assert!(!r.segment(n.file_id).0.sealed);
        assert_eq!(r.fs.read(&p).unwrap().len() as u64, HEADER + inside);
        r.shutdown();
        r.open();
        assert_eq!(r.positions(), r.acked);
        // The recovery entry takes the position after the mark's.
        assert_eq!(r.acked.keys().next(), Some(&(m.last_sequence + 2)));
        assert_eq!(r.records().len(), 1);
    }
}

#[test]
fn a_segment_that_ends_at_the_mark_with_its_last_batch_damaged_is_sealed_past_the_lost_bytes() {
    let (mut r, n, p, b) = three_batches();
    let m = r.mark();
    r.fs.poke(&p, (b[2].offset + 8) as usize, &[0xff; 8]);
    r.cut(&p, m.offset);
    let report = r.open();
    assert_eq!(report.losses, [expected_loss(Some(&b[1]), &m)]);
    assert!(report.entry.is_none() && r.recovery_entries().is_empty());
    assert_eq!(r.mark(), m);
    r.lose(&report.losses[0]);
    r.write_facts(2);
    r.seal();
    r.assert_no_fault();
    assert_eq!(r.mark().file_id, n.file_id + 1);
    let (sealed, sp) = r.segment(n.file_id);
    let bytes = r.fs.read(&sp).unwrap();
    let scanned = scan(&bytes, &identity(&sealed), ScanLimit::End).unwrap();
    assert_eq!(scanned.seal.expect("a seal").start, m.offset);
    assert_eq!(r.positions(), r.acked);
    assert_eq!(r.read_all(), r.acked);
}

#[test]
fn a_segment_cut_inside_its_header_or_to_nothing_is_reported_lost_up_to_the_mark() {
    // The last: the file is gone.
    let cuts = [Some(0), Some(1), Some(63), None];
    for (cut, boot) in cuts.into_iter().flat_map(|c| [(c, 1), (c, 2)]) {
        let (mut r, _, p, _) = three_batches();
        let m = r.mark();
        let mut early = r.reader();
        refresh(&mut early, &mut BTreeMap::new());
        r.boot = boot;
        match cut {
            Some(len) => r.cut(&p, len),
            None => r.fs.remove_file(&p).unwrap(),
        }
        let report = r.open();
        assert_eq!(report.losses, [expected_loss(None, &m)]);
        assert_eq!(report.deleted.len(), usize::from(cut.is_some()));
        r.lose(&report.losses[0]);
        // A reader that read a batch of the segment before the cut reports it missing (Q-951).
        assert!(matches!(
            early.refresh(),
            Err(ReaderError::SegmentMissing { file_id }) if file_id == m.file_id
        ));
        // The recovery entry moves the mark to a segment that is there, so a reader opens before any commit.
        let entries = r.recovery_entries();
        assert_eq!(entries.len(), 1, "{cut:?}, boot {boot}");
        assert_eq!(
            (entries[0].1.after, entries[0].1.tail_bytes),
            (m.last_sequence, 0)
        );
        assert_eq!(entries[0].0, r.mark().file_id);
        assert_eq!(r.read_all(), r.acked);
        let records = r.records();
        r.kill();
        let again = r.open().losses;
        assert_eq!(again.len(), 1);
        assert_eq!(
            (again[0].first, again[0].last),
            (Some(1), Some(m.last_sequence))
        );
        assert!(certain(&again[0]) && again[0].recorded);
        assert_eq!(r.records(), records);
        assert_eq!(r.recovery_entries(), entries);
        assert_eq!(r.read_all(), r.acked);
        r.write_facts(2);
        r.shutdown();
        r.open();
        assert!(r.acked.keys().all(|&k| k > m.last_sequence));
        assert_eq!(r.positions(), r.acked);
        assert_eq!(r.records().len(), 1);
    }
}

#[test]
fn a_start_over_a_short_segment_repeated_before_any_commit_records_the_loss_once() {
    let (mut r, _, p, b) = three_batches();
    let m = r.mark();
    r.cut(&p, b[1].end + 16);
    let first = r.open();
    let range = |l: &FoundLoss| (l.kind, l.cause, l.identity, l.first, l.last, l.recorded);
    let (records, entries, mark) = (r.records(), r.recovery_entries(), r.mark());
    assert_eq!((records.len(), entries.len()), (1, 1));
    assert_eq!(mark.last_sequence, m.last_sequence + 1);
    for _ in 0..3 {
        r.kill();
        let again = r.open();
        assert!(again.entry.is_none());
        let again: Vec<_> = again.losses.iter().map(range).collect();
        assert_eq!(again, [range(&first.losses[0])]);
        assert_eq!(r.mark().last_sequence, mark.last_sequence);
        assert_eq!(
            (r.records(), r.recovery_entries()),
            (records.clone(), entries.clone())
        );
    }
    r.lose(&first.losses[0]);
    r.write_facts(1);
    r.shutdown();
    r.open();
    assert_eq!(r.positions(), r.acked);
    assert_eq!(r.records().len(), 1);
}

/// Every fact at the positions of `items` a lookup of `r` finds, and whether it answered for the whole range.
fn look_up(r: &mut LogReader) -> (BTreeMap<u64, Item>, bool) {
    let wanted: Vec<Wanted> = (1..=3)
        .map(|series_id| Wanted {
            series_id,
            from: i64::MIN,
            to: i64::MAX,
        })
        .collect();
    let l = r.lookup(&wanted, &|_, _, _| true).unwrap();
    let facts = l
        .facts
        .into_iter()
        .map(|f| (f.position.sequence, Item::Fact(f.row)))
        .collect();
    (facts, l.complete.iter().all(|&c| c))
}

#[test]
fn a_reader_over_a_short_segment_returns_the_kept_batches_and_then_the_new_ones() {
    let (_, _, _, b) = three_batches();
    for cut in [HEADER, b[0].end, b[1].end, b[2].offset + 24, b[2].end - 8] {
        // The segment read again before it is sealed, or only after.
        for unsealed in [true, false] {
            let (mut r, _, p, _) = three_batches();
            r.cut(&p, cut);
            let report = r.open();
            r.lose(&report.losses[0]);
            let mut reader = r.reader();
            let mut held = BTreeMap::new();
            refresh(&mut reader, &mut held);
            assert_eq!(held, r.acked);
            assert_eq!(look_up(&mut reader), (r.acked.clone(), true));
            r.write_facts(2);
            if unsealed {
                refresh(&mut reader, &mut held);
                assert_eq!(held, r.acked);
                assert_eq!(look_up(&mut reader), (r.acked.clone(), true));
            }
            r.seal();
            r.write_facts(1);
            refresh(&mut reader, &mut held);
            assert_eq!(held, r.acked);
            assert_eq!(look_up(&mut reader), (r.acked.clone(), true));
            assert_eq!(r.read_all(), r.acked);
        }
    }
}

#[test]
fn a_reader_goes_on_past_a_segment_sealed_below_the_point_it_read_to_after_damage_in_place() {
    let (mut r, n, p, b) = three_batches();
    let m = r.mark();
    r.fs.poke(&p, (b[2].offset + 8) as usize, &[0xff; 8]);
    let mut reader = r.reader();
    let mut held = BTreeMap::new();
    refresh(&mut reader, &mut held);
    let report = r.open();
    r.lose(&report.losses[0]);
    assert_eq!(held, r.acked);
    // The next segment is taken into use and the process killed before the seal, which the next start then makes.
    r.pass_seal_interval();
    r.kill();
    assert_eq!(r.open().to_seal, [n.file_id]);
    r.seal();
    r.assert_no_fault();
    let (sealed, sp) = r.segment(n.file_id);
    let bytes = r.fs.read(&sp).unwrap();
    let scanned = scan(&bytes, &identity(&sealed), ScanLimit::End).unwrap();
    let start = scanned.seal.expect("a seal").start;
    assert!(start == b[1].end && start < m.offset);
    r.write_facts(2);
    refresh(&mut reader, &mut held);
    assert_eq!(held, r.acked);
    assert_eq!(r.read_all(), r.acked);
}

#[test]
fn a_reader_refuses_a_mark_off_a_block_boundary_past_the_point_it_read_to() {
    let (mut r, _, _, _) = three_batches();
    let mut reader = r.reader();
    refresh(&mut reader, &mut BTreeMap::new());
    craft_mark(&r, |m| m.offset += 4);
    let offset = r.mark().offset;
    assert!(matches!(
        reader.refresh(),
        Err(ReaderError::Unsupported { error: FormatError::ScanPoint { offset: at }, .. }) if at == offset
    ));
}

#[test]
fn a_start_over_a_short_segment_cut_at_every_operation_ends_as_an_uncut_one() {
    for emptied in [false, true] {
        let (base, n, p, b) = three_batches();
        let kept = (!emptied).then_some(&b[1]);
        base.cut(&p, if emptied { 0 } else { b[2].offset + 8 });
        cut_at_every_operation(&base, n.file_id, &expected_loss(kept, &base.mark()));
    }
}

fn cut_at_every_operation(base: &Rig, file_id: u64, loss: &FoundLoss) {
    // One start, a commit, the seal and a second commit, stopped after `ops` operations.
    let run = |ops: usize| {
        let mut r = Rig::on(base.fs.snapshot());
        r.acked = base.acked.clone();
        r.lose(loss);
        r.next = 100;
        r.fs.crash_after(ops);
        if r.try_open().is_some() {
            r.write_facts(2);
            r.seal();
            if !r.fs.crashed() {
                r.write_facts(1);
            }
        }
        let crashed = r.fs.crashed();
        r.kill();
        let report = r.open();
        assert!(report.losses.iter().all(|l| l.recorded), "after {ops}");
        r.write_facts(1);
        r.seal();
        r.assert_no_fault();
        r.kill();
        r.open();
        let found = r.positions();
        for (k, item) in &r.acked {
            assert_eq!(found.get(k), Some(item), "position {k} after {ops}");
        }
        assert!(
            found
                .keys()
                .all(|k| !(loss.first.unwrap()..=loss.last.unwrap()).contains(k))
        );
        // An entry that a stopped start wrote is adopted.
        let entries = r.recovery_entries();
        let moved = entries.iter().filter(|e| Some(e.1.after) == loss.last);
        assert_eq!(moved.count(), 1, "after {ops}: {entries:?}");
        let records: Vec<_> = r.records().iter().map(|l| (l.first.1, l.last.1)).collect();
        assert_eq!(
            records,
            [(loss.first.unwrap(), loss.last.unwrap())],
            "after {ops}"
        );
        let left = r.segments().into_iter().find(|s| s.0.file_id == file_id);
        assert_eq!(
            left.map(|s| s.0.sealed),
            (loss.first != Some(1)).then_some(true),
            "after {ops}"
        );
        crashed
    };
    let mut ops = 0;
    while run(ops) {
        ops += 1;
    }
    assert!(ops > 20, "{ops} operations");
}

/// Replaces the mark file with one slot: the current mark, changed by `f`.
fn craft_mark(r: &Rig, f: impl FnOnce(&mut MarkSlot)) {
    let mut m = r.mark();
    m.counter += 1;
    f(&mut m);
    let file = r.fs.open(&r.log("MARK"), OpenMode::ReadWrite).unwrap();
    file.write_at(&encode_mark_file([Some(m), None]), 0)
        .unwrap();
}

#[test]
fn a_mark_offset_near_the_largest_value_does_not_overflow_a_start() {
    for (boot, above) in [(1, 0), (1, 3), (2, 0), (2, 3)] {
        let (mut r, _, _, b) = three_batches();
        craft_mark(&r, |m| {
            m.offset = u64::MAX - 7;
            m.last_sequence += above;
        });
        let m = r.mark();
        r.boot = boot;
        let report = r.open();
        let expected: Vec<_> = (above > 0)
            .then(|| expected_loss(Some(&b[2]), &m))
            .into_iter()
            .collect();
        assert_eq!(report.losses, expected);
        r.write_facts(2);
        r.seal();
        r.shutdown();
        r.open();
        assert!(r.acked.keys().any(|&k| k > m.last_sequence));
        assert_eq!(r.positions(), r.acked);
    }
}

#[test]
fn a_recovery_entry_with_the_largest_tail_length_does_not_overflow_a_start() {
    for boot in [1, 2] {
        let (mut r, n, p, _) = three_batches();
        let m = r.mark();
        let entry = BatchContent {
            first_sequence: m.last_sequence + 1,
            received_at: r.clock.wall(),
            items: vec![Item::from(Entry::Recovery(Recovery {
                after: m.last_sequence,
                stamp: Some(ResetStamp::new_at(m.last_sequence + 1)),
                boot_id: [boot; 16],
                tail_bytes: u64::MAX,
                readable_commits: 0,
                mark_state: MarkState::Readable,
                id_floor: 0,
                consumers: Vec::new(),
            }))],
        };
        let bytes = entry
            .encode(&identity(&n), m.offset, r.clock.wall())
            .unwrap();
        r.fs.poke(&p, m.offset as usize, &bytes);
        r.boot = boot;
        let report = r.open();
        assert!(report.entry.expect("an entry").adopted);
        r.write_facts(1);
        r.shutdown();
        r.open();
        assert_eq!(r.positions(), r.acked);
    }
}

#[test]
fn a_mark_segment_cut_to_nothing_beside_an_earlier_one_awaiting_its_seal_keeps_both_sides() {
    // The earlier segment's seal not begun, or stopped at any of its operations.
    for seal_ops in [None, Some(0), Some(1), Some(2), Some(3)] {
        let mut r = Rig::new();
        r.open();
        r.write_facts(3);
        r.write_facts(2);
        r.pass_seal_interval();
        let earlier = r.mark().file_id;
        r.write_facts(4);
        if let Some(n) = seal_ops {
            r.fs.crash_after(n);
            r.seal();
        }
        r.kill();
        let m = r.mark();
        assert_eq!(m.file_id, earlier + 1);
        assert!(!r.segment(earlier).0.sealed);
        r.cut(&r.segment(m.file_id).1, 0);

        let report = r.open();
        assert_eq!(report.losses.len(), 1, "{seal_ops:?}");
        let l = report.losses[0].clone();
        assert_eq!((l.first, l.last, l.recorded), (Some(6), Some(9), true));
        r.lose(&l);
        let mut reader = r.reader();
        let mut held = BTreeMap::new();
        refresh(&mut reader, &mut held);
        assert_eq!(held, r.acked, "{seal_ops:?}");
        r.write_facts(1);
        r.assert_no_fault();
        refresh(&mut reader, &mut held);
        assert_eq!(held, r.acked, "{seal_ops:?}");
        for boot in [1, 2] {
            r.boot = boot;
            r.kill();
            let again = r.open();
            let first: Vec<_> = again.losses.iter().map(|x| (x.kind, x.first)).collect();
            assert_eq!(first, [(l.kind, l.first)], "{seal_ops:?}, boot {boot}");
            assert_eq!(r.positions(), r.acked, "{seal_ops:?}");
            assert_eq!(r.read_all(), r.acked, "{seal_ops:?}");
            assert_eq!(r.records().len(), 1, "{seal_ops:?}");
            r.write_facts(1);
        }
        r.shutdown();
        assert_eq!(r.positions(), r.acked, "{seal_ops:?}");
        let (sealed, sp) = r.segment(earlier);
        assert!(sealed.sealed, "{seal_ops:?}");
        let last = batches_of(&r.fs.read(&sp).unwrap(), &sealed).pop().unwrap();
        assert_eq!(last.content.last_sequence(), 5, "{seal_ops:?}");
    }
}

/// Segment 1 awaiting its seal and three batches, two of them in segment 2, which holds the mark; the process killed.
fn mark_segment_beside_one_awaiting_its_seal() -> Rig {
    let mut r = Rig::new();
    r.open();
    r.write_facts(3);
    r.write_facts(2);
    r.pass_seal_interval();
    let earlier = r.mark().file_id;
    r.write_facts(4);
    r.kill();
    assert_eq!((earlier, r.mark().file_id), (1, 2));
    assert!(!r.segment(earlier).0.sealed);
    r
}

#[test]
fn a_start_over_a_lost_mark_segment_beside_an_earlier_one_cut_at_every_operation_leaves_one_entry()
{
    for missing in [false, true] {
        let mut base = mark_segment_beside_one_awaiting_its_seal();
        let m = base.mark();
        let (_, p) = base.segment(m.file_id);
        if missing {
            base.fs.remove_file(&p).unwrap();
        } else {
            base.cut(&p, 0);
        }
        base.acked.retain(|&k, _| k <= 5);
        let (mut ops, mut adopted) = (0, 0);
        loop {
            let mut r = Rig::on(base.fs.snapshot());
            r.acked = base.acked.clone();
            r.next = 100;
            r.fs.crash_after(ops);
            let finished = r.try_open().is_some();
            r.kill();
            let report = r.open();
            adopted += usize::from(!finished && report.entry.is_some_and(|e| e.adopted));
            let at = format!("missing {missing}, stopped after {ops}");
            let entries = r.recovery_entries();
            assert_eq!(entries.len(), 1, "{at}: {entries:?}");
            assert_eq!(
                (entries[0].1.after, entries[0].1.tail_bytes),
                (9, 0),
                "{at}"
            );
            assert_eq!(entries[0].0, r.mark().file_id, "{at}");
            assert_eq!(lost_positions(&r), [(6, 9)], "{at}");
            assert_eq!(r.positions(), r.acked, "{at}");
            assert_eq!(r.read_all(), r.acked, "{at}");
            r.write_facts(1);
            r.seal();
            r.assert_no_fault();
            assert!(r.segment(1).0.sealed, "{at}");
            assert_eq!(r.positions(), r.acked, "{at}");
            assert_eq!(r.read_all(), r.acked, "{at}");
            if finished {
                break;
            }
            ops += 1;
        }
        assert!(ops > 10, "{ops} operations");
        assert!(adopted > 0);
    }
}

fn lost_positions(r: &Rig) -> Vec<(u64, u64)> {
    let records = r.records();
    records.iter().map(|l| (l.first.1, l.last.1)).collect()
}

#[test]
fn a_lost_mark_segment_before_one_in_use_by_its_header_alone_puts_the_entry_in_the_later_one() {
    for boot in [1, 2] {
        let mut r = Rig::new();
        r.open();
        r.write_facts(3);
        r.pass_seal_interval();
        r.kill();
        let m = r.mark();
        assert_eq!(m.file_id, 1);
        r.cut(&r.segment(1).1, 0);
        r.boot = boot;
        let report = r.open();
        assert!(matches!(&report.losses[..], [l] if certain(l) && l.recorded));
        assert_eq!(lost_positions(&r), [(1, 3)]);
        r.lose(&report.losses[0]);
        let entries = r.recovery_entries();
        assert!(matches!(&entries[..], [(2, e)] if e.after == 3 && e.tail_bytes == 0));
        assert_eq!(r.mark().file_id, 2);
        r.write_facts(1);
        r.kill();
        r.open();
        assert_eq!(r.positions(), r.acked);
        assert_eq!(r.read_all(), r.acked);
        assert_eq!(r.recovery_entries(), entries);
    }
}

#[test]
fn seal_bytes_left_beside_a_lost_mark_segment_are_a_possible_loss_on_a_new_boot_only() {
    for (boot, seal_ops) in [
        (1, 0),
        (1, 1),
        (1, 2),
        (1, 3),
        (2, 0),
        (2, 1),
        (2, 2),
        (2, 3),
    ] {
        let mut r = mark_segment_beside_one_awaiting_its_seal();
        r.open();
        r.fs.crash_after(seal_ops);
        r.seal();
        r.kill();
        r.cut(&r.segment(2).1, 0);
        r.boot = boot;
        let first = r.open().losses;
        let possible = first.iter().filter(|l| !certain(l));
        // The seal blocks are written by the seal's first operation (Q-13590).
        assert_eq!(possible.count(), usize::from(boot == 2 && seal_ops > 0));
        r.kill();
        assert!(r.open().losses.iter().all(certain));
        r.lose(first.iter().find(|l| certain(l)).unwrap());
        assert_eq!(r.positions(), r.acked);
        assert_eq!(r.read_all(), r.acked);
    }
}

/// What a generated batch holds.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Facts,
    Entries,
    Mixed,
}

/// Bytes past the mark that no call was answered for.
#[derive(Clone, Copy, Debug)]
enum Beyond {
    Nothing,
    Torn,
    Whole,
}

/// A place in the segment's image; `batch` and `at` are scaled to what the image holds.
#[derive(Clone, Copy, Debug)]
enum Place {
    Any,
    Header,
    BatchStart,
    CommitStart,
    InData,
    InCommit,
    Mark,
    JustPastMark,
}

/// `at` of 65,536 parts of `lo..=hi`.
fn within(lo: u64, hi: u64, at: u16) -> u64 {
    lo + (hi - lo + 1) * u64::from(at) / (1 << 16)
}

fn cut_length(place: Place, batch: u8, at: u16, batches: &[Held], mark: u64) -> u64 {
    let b = &batches[usize::from(batch) % batches.len()];
    let commit = b.end - COMMIT_BLOCK;
    match place {
        Place::Any => within(0, mark + 256, at),
        Place::Header => within(0, HEADER, at),
        Place::BatchStart => b.offset,
        Place::CommitStart => commit,
        Place::InData => within(b.offset + 1, commit - 1, at),
        Place::InCommit => within(commit + 1, b.end - 1, at),
        Place::Mark => mark,
        Place::JustPastMark => within(mark + 1, mark + 256, at),
    }
}

fn place() -> impl Strategy<Value = Place> {
    prop_oneof![
        3 => Just(Place::Any),
        1 => Just(Place::Header),
        2 => Just(Place::BatchStart),
        2 => Just(Place::CommitStart),
        3 => Just(Place::InData),
        3 => Just(Place::InCommit),
        1 => Just(Place::Mark),
        2 => Just(Place::JustPastMark),
    ]
}

fn batch() -> impl Strategy<Value = (Kind, usize)> {
    let kind = prop_oneof![Just(Kind::Facts), Just(Kind::Entries), Just(Kind::Mixed)];
    (kind, 1usize..=12)
}

fn items(r: &mut Rig, (kind, n): (Kind, usize)) -> Vec<Item> {
    let mut v = r.facts(n);
    for (k, item) in v.iter_mut().enumerate() {
        if matches!(kind, Kind::Entries) || matches!(kind, Kind::Mixed) && k % 3 == 1 {
            *item = alias((r.next as usize * 16 + k) as u32);
        }
    }
    v
}

proptest! {
    #[test]
    fn every_length_of_the_open_segment_opens_reports_the_loss_exactly_and_takes_readings(
        before in proptest::option::of(batch()),
        batches in proptest::collection::vec(batch(), 1..=4),
        after in proptest::collection::vec(batch(), 1..=3),
        beyond in prop_oneof![Just(Beyond::Nothing), Just(Beyond::Torn), Just(Beyond::Whole)],
        place in place(),
        which in any::<u8>(),
        at in any::<u16>(),
        new_boot in any::<bool>(),
        seal_early in any::<bool>(),
        missing in proptest::bool::weighted(0.1),
    ) {
        let mut r = Rig::new();
        r.open();
        if let Some(b) = before {
            let v = items(&mut r, b);
            r.write(v);
            r.pass_seal_interval();
            r.seal();
        }
        for b in batches {
            let v = items(&mut r, b);
            r.write(v);
        }
        r.assert_no_fault();
        // Readers that outlive the writer: one that read before the cut, one that starts after it.
        let mut readers = Vec::new();
        if !new_boot {
            let mut reader = r.reader();
            let mut held = BTreeMap::new();
            refresh(&mut reader, &mut held);
            prop_assert_eq!(&held, &r.acked);
            readers.push((reader, held));
        }
        r.kill();
        let m = r.mark();
        let (n, p) = r.segment(m.file_id);
        let written = batches_of(&r.fs.read(&p).unwrap(), &n);
        prop_assert_eq!(written.last().unwrap().end, m.offset);
        let unanswered = BatchContent {
            first_sequence: m.last_sequence + 1,
            received_at: r.clock.wall(),
            items: r.facts(2),
        };
        let bytes = unanswered.encode(&identity(&n), m.offset, r.clock.wall()).unwrap();
        match beyond {
            Beyond::Nothing => {}
            Beyond::Torn => r.fs.poke(&p, m.offset as usize, &bytes[..bytes.len() - 32]),
            Beyond::Whole => r.fs.poke(&p, m.offset as usize, &bytes),
        }
        let cut = if missing {
            r.fs.remove_file(&p).unwrap();
            0
        } else {
            let cut = cut_length(place, which, at, &written, m.offset);
            r.cut(&p, cut);
            cut
        };
        if cut < HEADER {
            // The segment is gone: a reader that read a batch of it reports it missing (Q-951).
            readers.clear();
        }

        let kept = written.iter().rfind(|b| b.end <= cut);
        let mut expected: Vec<FoundLoss> = Vec::new();
        if cut < m.offset {
            let mut l = expected_loss(kept, &m);
            if kept.is_none() {
                let first = written[0].content.first_sequence;
                (l.identity, l.first) = (first, Some(first));
            }
            r.lose(&l);
            expected.push(l);
        }
        // A new boot keeps a whole batch past the mark (rule 3); the same boot truncates it (rule 1).
        let whole = matches!(beyond, Beyond::Whole) && cut >= m.offset + bytes.len() as u64;
        if whole && new_boot {
            r.acked.extend(by_position([&unanswered]));
        }

        let lengths = r.open_lengths();
        r.boot += u8::from(new_boot);
        let report = r.open();
        let losses: Vec<_> = report.losses.iter().filter(|l| certain(l)).cloned().collect();
        prop_assert_eq!(&losses, &expected);
        let ranges: Vec<_> = r.records().iter().map(|l| (l.file_id, l.first.1, l.last.1, l.length, l.cause)).collect();
        let named: Vec<_> = expected.iter()
            .map(|l| (l.file_id, l.first.unwrap(), l.last.unwrap(), l.bytes, l.cause))
            .collect();
        prop_assert_eq!(&ranges, &named);
        prop_assert_eq!(&r.positions(), &r.acked);
        if cut < m.offset {
            let entries = r.recovery_entries();
            let after: Vec<_> = entries.iter().map(|e| (e.0, e.1.after)).collect();
            prop_assert_eq!(after, [(r.mark().file_id, m.last_sequence)]);
            prop_assert!(r.mark().file_id > m.file_id);
        }

        if !new_boot {
            let mut reader = r.reader();
            let mut held = BTreeMap::new();
            refresh(&mut reader, &mut held);
            prop_assert_eq!(&held, &r.acked);
            readers.push((reader, held));
        }

        for b in after {
            let v = items(&mut r, b);
            let n = v.len();
            let had = r.acked.len();
            r.write(v);
            r.assert_no_fault();
            prop_assert_eq!(r.acked.len(), had + n);
            prop_assert!(*r.acked.keys().last().unwrap() >= m.last_sequence + n as u64);
            r.assert_none_grew(&lengths);
            if seal_early {
                r.seal();
            }
            for (reader, held) in &mut readers {
                refresh(reader, held);
                prop_assert_eq!(&*held, &r.acked);
            }
        }
        prop_assert_eq!(&r.positions(), &r.acked);
        prop_assert_eq!(&r.read_all(), &r.acked);
        r.shutdown();
        for (reader, held) in &mut readers {
            refresh(reader, held);
            prop_assert_eq!(&*held, &r.acked);
        }
        for boot in [r.boot, r.boot + 1] {
            r.boot = boot;
            let again = r.open();
            prop_assert!(again.losses.iter().filter(|l| certain(l)).all(|l| l.recorded));
            prop_assert_eq!(r.records().len(), expected.len());
            prop_assert_eq!(&r.positions(), &r.acked);
            r.shutdown();
        }
        prop_assert_eq!(&r.read_all(), &r.acked);
    }
}
