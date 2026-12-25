use kvik_log::reader::ReadEvent;

use super::*;
use crate::durable::tree::tests::a_find;

fn p(sequence: u64) -> LogPos {
    at((0, sequence))
}

fn range(first: u64, last: u64, positions: Option<u64>) -> LostRange {
    LostRange {
        identity: (0, first),
        first: (0, first),
        last: (0, last),
        file_id: 1,
        offset: 0,
        length: 1,
        cause: kvik_log::manifest::LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        positions,
    }
}

/// A read that takes the batch `first..=last`, which lies at ten times its first position.
fn read(latch: &Latch, recorded: &[LostRange], first: u64, last: u64) {
    latch.read_events(recorded, &[batch(10 * first, first, last)]);
}

fn log_range(r: &LostRange) -> LogRange {
    let mut one = log_ranges(std::slice::from_ref(r));
    one.next().unwrap()
}

/// What `latch` leaves out over `recorded`.
fn left_out(latch: &Latch, recorded: &List) -> Arc<LeftOut> {
    latch.left_out(recorded, Served::AsMet)
}

/// The spans of the log among it.
fn out(latch: &Latch, recorded: &List) -> Vec<(u64, u64)> {
    let left_out = left_out(latch, recorded);
    let spans = left_out.log().iter();
    spans.map(|(a, z)| (a.sequence, z.sequence)).collect()
}

#[test]
fn a_batch_inside_a_range_of_a_compacted_file_is_not_held() {
    let latch = Latch::default();
    let recorded: List = [range(10, 19, Some(10)), range(30, 39, None)].into();
    read(&latch, &recorded, 12, 14);
    assert!(!latch.holds_any());
    read(&latch, &recorded, 19, 30);
    assert_eq!(out(&latch, &recorded), [(31, 39)]);
    let hash = left_out(&latch, &recorded).hash_at(p(20));
    assert_ne!(hash, 0, "the file's stays");
}

#[test]
fn a_find_clears_only_the_spans_it_overlaps() {
    for noted in [true, false] {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
        read(&latch, &recorded, 10, 19);
        read(&latch, &recorded, 30, 39);
        assert!(out(&latch, &recorded).is_empty());
        let lose = |first, last| {
            let f = a_find(0, first, last);
            if noted {
                latch.note(&[f]);
            } else {
                latch.read_lost([&f]);
            }
        };
        lose(20, 29);
        assert_eq!(latch.held_cleared(), 0, "beside both");
        lose(39, 45);
        let want = if noted { (20, 45) } else { (30, 39) };
        assert_eq!(out(&latch, &recorded), [want], "the batch whole");
        assert_eq!(latch.held_cleared(), 1);
    }
}

#[test]
fn a_batch_that_extends_a_held_row_is_held_whole() {
    let latch = Latch::default();
    let recorded: List = [range(10, 19, None)].into();
    read(&latch, &recorded, 10, 10);
    read(&latch, &recorded, 10, 14);
    latch.read_lost([&a_find(0, 13, 13)]);
    assert_eq!(out(&latch, &recorded), [(10, 19)]);
}

fn batch(offset: u64, first: u64, last: u64) -> ReadEvent {
    ReadEvent::Batch(kvik_log::reader::ReadBatch {
        file_id: 1,
        offset,
        first: p(first),
        last: p(last),
        commit_time: 0,
        content: kvik_log::content::BatchContent {
            first_sequence: first,
            received_at: 0,
            items: Vec::new(),
        },
    })
}

#[test]
fn a_lookup_that_passes_a_region_over_clears_the_batches_that_begin_in_it_and_is_a_change() {
    let latch = Latch::default();
    let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
    latch.read_events(
        &recorded,
        &[batch(100, 10, 19), batch(200, 20, 29), batch(300, 30, 39)],
    );
    let changes = latch.changes();
    let pass = |a, z| {
        let mark = scan_again(&latch).len();
        assert!(latch.judge(mark, |_, _, _| true, 1, a, z));
    };
    pass(200, 300);
    pass(101, 200);
    assert_eq!((latch.changes(), latch.held_cleared()), (changes, 0));
    pass(300, 400);
    assert_eq!(out(&latch, &recorded), [(30, 39)]);
    assert_eq!(latch.held_cleared(), 1);
    assert!(latch.changes() > changes, "a fold held over nodes goes");
    let changes = latch.changes();
    pass(300, 400);
    assert_eq!(
        (latch.changes(), latch.held_cleared()),
        (changes, 1),
        "once"
    );
    // Read whole once more, as a lookup finds it.
    note(&latch, &recorded, 1, &[(300, 30, 39)], 35);
    assert!(out(&latch, &recorded).is_empty());
    pass(300, 400);
    assert_eq!(out(&latch, &recorded), [(30, 39)]);
}

#[test]
fn the_list_left_out_is_one_arc_until_what_was_read_whole_changes() {
    let latch = Latch::default();
    let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
    let other: List = recorded.to_vec().into();
    assert_eq!(out(&latch, &recorded), [(10, 19), (30, 39)]);
    read(&latch, &recorded, 10, 12);
    let (one, two) = (left_out(&latch, &recorded), left_out(&latch, &other));
    assert_eq!(out(&latch, &other), [(13, 19), (30, 39)]);
    assert_eq!(one, two);
    let changes = latch.changes();
    read(&latch, &recorded, 10, 12);
    assert_eq!(latch.changes(), changes, "nothing new");
    assert!(Arc::ptr_eq(&left_out(&latch, &recorded), &one));
    assert!(Arc::ptr_eq(&left_out(&latch, &other), &two));
    read(&latch, &recorded, 35, 35);
    assert!(latch.changes() > changes);
    assert_eq!(out(&latch, &recorded), [(13, 19), (30, 34), (36, 39)]);
}

#[test]
fn a_batch_above_every_record_changes_nothing() {
    let latch = Latch::default();
    let recorded: List = [range(10, 19, None)].into();
    read(&latch, &recorded, 20, 29);
    read(&latch, &[], 10, 19);
    assert_eq!((latch.changes(), latch.holds_any()), (0, false));
}

fn row(sequence: u64) -> FoundFact {
    FoundFact {
        position: p(sequence),
        received_at: 0,
        row: kvik_log::facts::FactRow {
            series_id: 1,
            t: 0,
            quality: kvik_log::facts::Quality::Good,
            flags: Default::default(),
            value: kvik_log::facts::Value::F64(0),
            changed_at: None,
        },
    }
}

/// The first position of each range to read for a lookup that returned `rows`, with the row that asks for it.
fn unread(latch: &Latch, recorded: &[LostRange], rows: &[u64]) -> Vec<(u64, u64)> {
    let facts: Vec<_> = rows.iter().map(|s| row(*s)).collect();
    let ranges = latch.unread(recorded, &facts, |p| p.sequence >= 90);
    ranges
        .iter()
        .map(|(r, p)| (r.first.sequence, p.sequence))
        .collect()
}

fn whole(batches: &[(u64, u64, u64)]) -> Vec<WholeBatch> {
    let whole = batches.iter().map(|&(offset, first, last)| WholeBatch {
        file_id: 1,
        offset,
        first: p(first),
        last: p(last),
    });
    whole.collect()
}

/// What a lookup that returned `row` and began at the latch as it is notes of `recorded[range]`.
fn note(
    latch: &Latch,
    recorded: &[LostRange],
    range: usize,
    batches: &[(u64, u64, u64)],
    row: u64,
) {
    let cleared = latch.held_cleared();
    let row = Some(p(row));
    latch.read_range(
        recorded,
        &log_range(&recorded[range]),
        &whole(batches),
        row,
        cleared,
    );
}

fn scan_again(latch: &Latch) -> Vec<u64> {
    latch.lock().scan_again.clone()
}

#[test]
fn a_lookup_names_each_range_it_returned_an_unheld_row_of_once_with_that_row() {
    let latch = Latch::default();
    let recorded = [
        range(10, 19, None),
        range(15, 17, None),
        range(30, 39, None),
        range(50, 59, None),
    ];
    assert_eq!(unread(&latch, &recorded, &[]), []);
    assert_eq!(unread(&latch, &[], &[10]), []);
    assert_eq!(unread(&latch, &recorded, &[9, 20, 29, 40, 60]), []);
    let rows = [9, 10, 16, 19, 39, 40];
    assert_eq!(
        unread(&latch, &recorded, &rows),
        [(10, 10), (15, 16), (30, 39)]
    );
    read(&latch, &recorded, 10, 12);
    assert_eq!(unread(&latch, &recorded, &[10, 12]), []);
    assert_eq!(unread(&latch, &recorded, &[12, 13]), [(10, 13)]);
}

/// Q-10445.
#[test]
fn a_compacted_range_is_never_read() {
    let latch = Latch::default();
    let recorded = [range(10, 19, Some(10)), range(90, 99, None)];
    assert_eq!(
        unread(&latch, &recorded, &[12, 95]),
        [],
        "a file's, one served"
    );
    let recorded = [range(80, 99, None)];
    assert_eq!(unread(&latch, &recorded, &[92, 95]), []);
    assert_eq!(unread(&latch, &recorded, &[85, 95]), [(80, 85)]);
}

#[test]
fn a_range_read_is_one_change_that_holds_each_of_its_batches_with_its_place() {
    let latch = Latch::default();
    let recorded: List = [range(10, 19, None)].into();
    let changes = latch.changes();
    note(&latch, &recorded, 0, &[(100, 10, 12), (130, 13, 15)], 11);
    assert_eq!(latch.changes(), changes + 1);
    assert_eq!(out(&latch, &recorded), [(16, 19)]);
    assert_eq!(unread(&latch, &recorded, &[10, 12, 13, 15]), []);
    note(&latch, &recorded, 0, &[(100, 10, 12), (130, 13, 15)], 11);
    assert_eq!(latch.changes(), changes + 1, "nothing new");
    let pass = |a, z| latch.judge(0, |_, _, _| true, 1, a, z);
    pass(100, 130);
    assert_eq!(
        out(&latch, &recorded),
        [(10, 12), (16, 19)],
        "the other stands"
    );
    pass(130, 160);
    assert_eq!(out(&latch, &recorded), [(10, 19)]);
}

#[test]
fn a_row_no_batch_covers_is_held_alone() {
    let latch = Latch::default();
    let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
    note(&latch, &recorded, 0, &[(130, 13, 15)], 11);
    note(&latch, &recorded, 1, &[], 33);
    assert_eq!(
        out(&latch, &recorded),
        [(10, 10), (12, 12), (16, 19), (30, 32), (34, 39)]
    );
    assert_eq!(
        unread(&latch, &recorded, &[11, 12, 33, 34]),
        [],
        "not again"
    );
    latch.read_lost([&a_find(0, 33, 33)]);
    assert_eq!(
        out(&latch, &recorded),
        [(10, 10), (12, 12), (16, 19), (30, 39)]
    );
    assert_eq!(unread(&latch, &recorded, &[12, 34]), [(30, 34)]);
    let changes = latch.changes();
    let cleared = latch.held_cleared();
    latch.read_range(&recorded, &log_range(&recorded[1]), &[], None, cleared);
    assert_eq!(latch.changes(), changes, "no row to hold");
}

#[test]
fn a_range_read_while_a_hold_was_cleared_is_not_noted() {
    let latch = Latch::default();
    let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
    read(&latch, &recorded, 30, 39);
    let cleared = latch.held_cleared();
    latch.read_lost([&a_find(0, 30, 39)]);
    let batches = whole(&[(100, 10, 19)]);
    let read = |cleared| {
        latch.read_range(
            &recorded,
            &log_range(&recorded[0]),
            &batches,
            Some(p(10)),
            cleared,
        );
        out(&latch, &recorded)
    };
    assert_eq!(read(cleared), [(10, 19), (30, 39)]);
    assert_eq!(read(latch.held_cleared()), [(30, 39)]);
}

/// Two lookup readers: one keeps the region it passed over while a read finds it whole.
#[test]
fn a_lookup_begun_before_a_segment_was_to_be_scanned_again_takes_nothing_away() {
    let latch = Latch::default();
    let recorded: List = [range(10, 19, None)].into();
    let pass = |mark, file| assert!(latch.judge(mark, |_, _, _| true, file, 100, 200));
    pass(0, 1);
    read(&latch, &recorded, 10, 19);
    assert_eq!(scan_again(&latch), [1]);
    pass(0, 1);
    assert!(out(&latch, &recorded).is_empty(), "begun before");
    assert_eq!(latch.held_cleared(), 0);
    pass(1, 1);
    assert_eq!(out(&latch, &recorded), [(10, 19)], "begun after");
}

#[test]
fn a_segment_to_be_scanned_again_guards_no_other() {
    let latch = Latch::default();
    let mut recorded = [range(10, 19, None), range(30, 39, None)];
    recorded[1].file_id = 2;
    let recorded: List = recorded.into();
    assert!(latch.judge(0, |_, _, _| true, 2, 300, 400));
    read(&latch, &recorded, 10, 19);
    read(&latch, &recorded, 30, 39);
    assert_eq!(scan_again(&latch), [2]);
    assert!(latch.judge(0, |_, _, _| true, 1, 100, 200));
    assert_eq!(out(&latch, &recorded), [(10, 19)]);
}

#[test]
fn a_batch_already_held_adds_no_segment_to_scan_again() {
    let latch = Latch::default();
    let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
    // The other range of the segment stays lost, so each lookup passes it over.
    let pass = || latch.judge(0, |_, _, _| true, 1, 300, 400);
    pass();
    read(&latch, &recorded, 10, 19);
    assert_eq!(scan_again(&latch), [1]);
    for _ in 0..3 {
        pass();
        read(&latch, &recorded, 10, 19);
        note(&latch, &recorded, 0, &[(100, 10, 19)], 10);
    }
    assert_eq!(scan_again(&latch), [1]);
}

#[test]
fn a_range_held_from_a_withdrawal_is_read_once_for_the_places_of_its_batches() {
    let latch = Latch::default();
    let recorded: List = [range(10, 19, None)].into();
    latch.set_recorded(&recorded);
    let find = a_find(0, 10, 19);
    let file_id = find.report.file_id.unwrap();
    latch.note(&[find]);
    latch.withdraw(file_id);
    assert!(out(&latch, &recorded).is_empty());
    let changes = latch.changes();
    assert_eq!(unread(&latch, &recorded, &[12]), [(10, 12)]);
    note(&latch, &recorded, 0, &[(100, 10, 19)], 12);
    assert_eq!(unread(&latch, &recorded, &[12]), []);
    assert_eq!(latch.changes(), changes, "the answer is the same");
    let mark = scan_again(&latch).len();
    assert!(latch.judge(mark, |_, _, _| true, 1, 100, 200));
    assert_eq!(out(&latch, &recorded), [(10, 19)]);
}

/// A withdrawal holds two batches as one span.
#[test]
fn a_batch_taken_away_leaves_its_neighbour_held() {
    let latch = Latch::default();
    let recorded: List = [range(10, 19, None)].into();
    latch.set_recorded(&recorded);
    let find = a_find(0, 10, 19);
    latch.note(std::slice::from_ref(&find));
    latch.withdraw(find.report.file_id.unwrap());
    note(&latch, &recorded, 0, &[(100, 10, 14), (150, 15, 19)], 12);
    assert!(out(&latch, &recorded).is_empty());
    latch.read_lost([&a_find(0, 12, 12)]);
    assert_eq!(out(&latch, &recorded), [(10, 14)]);
    assert_eq!(unread(&latch, &recorded, &[15]), []);
}

#[test]
fn a_loss_found_is_left_out_like_a_recorded_one_until_it_reads_whole_or_is_withdrawn() {
    let latch = Latch::default();
    let recorded: List = [range(10, 19, None)].into();
    let find = a_find(0, 30, 39);
    latch.note(&[find.clone(), a_find(0, 12, 14)]);
    assert_eq!(out(&latch, &recorded), [(10, 19), (30, 39)]);
    assert_eq!(unread(&latch, &recorded, &[35]), [(30, 35)]);
    let changes = latch.changes();
    read(&latch, &recorded, 30, 34);
    assert!(latch.changes() > changes);
    assert_eq!(out(&latch, &recorded), [(10, 19), (35, 39)]);
    assert!(!latch.holds_any(), "no recorded range");
    // The bytes of the batch, lost again: `a_find` puts the region elsewhere.
    latch.note(&[a_find(0, 30, 34)]);
    assert_eq!(out(&latch, &recorded), [(10, 19), (30, 39)]);
    latch.withdraw(find.report.file_id.unwrap());
    assert_eq!(out(&latch, &recorded), [(10, 19)]);
}

#[test]
fn a_lookup_that_passes_over_a_found_region_read_whole_since_takes_it_away() {
    let latch = Latch::default();
    let recorded: List = [].into();
    let find = a_find(0, 30, 39);
    let (file, start, end) = (find.file_id, find.span.0, find.span.1);
    latch.note(&[find]);
    let pass = |mark| assert!(latch.judge(mark, |_, _, _| false, file, start, end));
    pass(0);
    let whole = WholeBatch {
        file_id: file,
        offset: start,
        first: p(30),
        last: p(39),
    };
    latch.hold_whole(&recorded, &[whole], 0);
    assert_eq!(scan_again(&latch), [file], "its reader keeps the region");
    pass(0);
    assert!(out(&latch, &recorded).is_empty(), "begun before");
    pass(1);
    assert_eq!(out(&latch, &recorded), [(30, 39)]);
}

/// Q-2182: the cut may hold the facts of a loss found after it.
#[test]
fn a_loss_found_after_the_cut_is_not_left_out_by_what_is_folded_from_it() {
    let latch = Latch::default();
    let recorded: List = [].into();
    let chunks = Chunks::default();
    latch.note(&[a_find(0, 10, 12)]);
    let found = latch.found_ranges();
    latch.note(&[a_find(0, 30, 39)]);
    let of = |l: &LeftOut| l.log().iter().map(|(a, _)| a.sequence).collect::<Vec<_>>();
    assert_eq!(of(&latch.met(&recorded, &chunks, &found)), [10]);
    assert_eq!(of(&left_out(&latch, &recorded)), [10, 30]);
}

/// Q-10445, Q-13584.
#[test]
fn what_compacted_files_serve_of_a_loss_found_is_not_left_out_and_the_seat_goes_by_the_last_meeting()
 {
    let latch = Latch::default();
    let recorded: List = [range(3, 4, None)].into();
    let files = [(7, (p(1), p(12)))];
    let chunks = Arc::new(Chunks::of_ranges(&[(0, 12)], &files, &[]));
    latch.note(&[a_find(0, 3, 6), a_find(0, 10, 15)]);
    let by = |l: &Latch| {
        let left_out = l.left_out(&recorded, Served::By(&chunks));
        let spans = left_out.log().iter();
        spans
            .map(|(a, z)| (a.sequence, z.sequence))
            .collect::<Vec<_>>()
    };
    let (whole, less) = ([(3, 6), (10, 15)], [(3, 4), (13, 15)]);
    assert_eq!(out(&latch, &recorded), whole, "never met");
    assert_eq!(by(&latch), less, "the record stays");
    let changes = latch.changes();
    let met = latch.met(&recorded, &chunks, &latch.found_ranges());
    assert_eq!(met, *latch.left_out(&recorded, Served::By(&chunks)));
    assert_eq!(out(&latch, &recorded), less);
    assert_eq!(latch.changes(), changes, "no fold is dropped for it");
    latch.mark_damaged((0, 7), "bad".into());
    assert_eq!(by(&latch), whole);
    assert_eq!(out(&latch, &recorded), less, "until the next meeting");
    latch.met(&recorded, &chunks, &latch.found_ranges());
    assert_eq!(out(&latch, &recorded), whole);
}
