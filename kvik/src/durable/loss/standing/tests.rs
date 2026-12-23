use super::super::tests::{find, record};
use super::*;

fn at(sequence: u64) -> LogPos {
    LogPos {
        generation: 0,
        sequence,
    }
}

#[test]
fn a_loss_found_stands_from_its_first_position_until_it_is_recorded_or_answered_for_the_floor() {
    let l = Latch::default();
    assert!(!l.unanswered_below(&[], at(99), 0));
    l.note(&[find(10, 12)]);
    let stands = |k, floor| l.unanswered_below(&[], at(k), floor);
    assert_eq!([stands(9, 0), stands(10, 0)], [false, true]);
    assert!(!l.unanswered_below(&[record(10, 10, 12)], at(10), 0));
    assert!(l.unanswered_below(&[record(10, 10, 11)], at(10), 0));

    l.answer(l.found_ranges(), 5);
    assert_eq!([4, 5, 6].map(|f| stands(99, f)), [true, false, false]);
    l.note(&[find(20, 20)]);
    assert!(stands(20, 5), "found since the discard");
    assert!(!stands(19, 5));
}

#[test]
fn a_checkpoint_answers_the_losses_above_the_k_it_starts_from_alone() {
    let l = Latch::default();
    l.note(&[find(10, 12)]);
    l.answer(l.found_ranges(), 5);
    l.note(&[find(20, 22)]);
    l.note(&[find(30, 32)]);
    let ranges = l.found_ranges();
    l.answer_above(ranges.clone(), at(20));
    let stands = |k, floor| l.unanswered_below(&[], at(k), floor);
    assert_eq!([19, 20, 30].map(|k| stands(k, 5)), [false, true, true]);
    l.answer_above(ranges, at(19));
    assert!(!stands(99, 5));
    assert!(stands(99, 4), "the first is answered from floor 5 on");
}

#[test]
fn a_loss_that_read_whole_after_its_discard_stands_again_when_found_again() {
    for last in [12, 10] {
        let l = Latch::default();
        let f = find(10, last);
        l.note(std::slice::from_ref(&f));
        l.answer(l.found_ranges(), 5);
        assert!(!l.unanswered_below(&[], at(99), 5));
        l.withdraw(f.file_id);
        assert!(!l.unanswered_below(&[], at(99), 0));
        l.note(&[f]);
        assert!(l.unanswered_below(&[], at(99), 5), "10 to {last}");
    }
}

#[test]
fn the_count_of_changes_rises_with_news_alone() {
    let l = Latch::default();
    let mut last = l.changes();
    let mut rose = |what: &str, want: bool| {
        let now = l.changes();
        assert_eq!(now != last, want, "{what}");
        last = now;
    };
    let f = find(10, 12);
    l.note(std::slice::from_ref(&f));
    rose("a find", true);
    l.note(std::slice::from_ref(&f));
    rose("the same find", false);
    l.note(&[find(10, 14)]);
    rose("the same region with a later end", true);
    l.push_recorded(record(20, 20, 20));
    rose("a record", true);
    assert_eq!(l.recorded().len(), 1);
    for want in [true, false] {
        l.mark_damaged((0, 7), "bad".into());
        rose("a mark", want);
    }
    for want in [true, false] {
        l.unmark_damaged((0, 7));
        rose("a mark dropped", want);
    }
    l.answer(l.found_ranges(), 1);
    rose("an answer", false);
    l.withdraw(f.file_id);
    rose("a withdrawal", true);
}
