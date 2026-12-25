use super::super::Served;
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
        l.note(&[f]);
        assert!(l.unanswered_below(&[], at(99), 5), "10 to {last}");
        l.answer(l.found_ranges(), 6);
        assert!(!l.unanswered_below(&[], at(99), 6), "10 to {last}");
    }
}

/// Q-13582.
#[test]
fn a_loss_withdrawn_after_it_was_answered_stands_until_the_next_discard() {
    for by_checkpoint in [false, true] {
        let l = Latch::default();
        let f = find(10, 12);
        l.note(std::slice::from_ref(&f));
        if by_checkpoint {
            l.answer_above(l.found_ranges(), at(9));
        } else {
            l.answer(l.found_ranges(), 5);
        }
        let stands = |k, floor| l.unanswered_below(&[], at(k), floor);
        assert!(!stands(99, 5));
        l.withdraw(f.file_id);
        assert!(l.found().is_empty());
        assert_eq!([9, 10].map(|k| stands(k, 5)), [false, true]);
        l.answer_above(l.found_ranges(), at(9));
        assert!(stands(99, 5), "no discard");
        l.answer(l.found_ranges(), 7);
        assert_eq!([6, 7, 8].map(|f| stands(99, f)), [true, false, false]);
        l.answer(l.found_ranges(), 9);
        assert!(!stands(99, 7), "answered once");
    }
}

#[test]
fn a_loss_withdrawn_before_any_answer_does_not_stand() {
    let l = Latch::default();
    let f = find(10, 12);
    l.note(std::slice::from_ref(&f));
    l.withdraw(f.file_id);
    assert!(!l.unanswered_below(&[], at(99), 0));
    // One answered elsewhere is no answer to it.
    let mut other = find(20, 22);
    other.report.file_id = Some(f.file_id + 1);
    l.note(&[other]);
    l.answer(l.found_ranges(), 5);
    l.note(std::slice::from_ref(&f));
    l.withdraw(f.file_id);
    assert!(!l.unanswered_below(&[], at(99), 5));
}

/// Q-13777.
#[test]
fn a_loss_withdrawn_after_the_job_folded_without_it_stands_until_the_next_discard() {
    let l = Latch::default();
    let f = find(10, 12);
    l.note(std::slice::from_ref(&f));
    l.folds();
    l.withdraw(f.file_id);
    assert!(l.unanswered_below(&[], at(99), 5));
    l.answer(l.found_ranges(), 6);
    assert!(!l.unanswered_below(&[], at(99), 6));
    l.note(std::slice::from_ref(&f));
    l.folds();
    // What the job folded before a discard is in no node after it.
    l.answer(Vec::new(), 7);
    l.withdraw(f.file_id);
    assert!(!l.unanswered_below(&[], at(99), 7));
}

#[test]
fn a_loss_withdrawn_between_the_cut_and_the_answer_is_not_answered_when_found_again() {
    for above in [false, true] {
        let l = Latch::default();
        let f = find(10, 12);
        l.note(std::slice::from_ref(&f));
        let ranges = l.found_ranges();
        l.withdraw(f.file_id);
        if above {
            l.answer_above(ranges, at(9));
        } else {
            l.answer(ranges, 5);
        }
        l.note(&[f]);
        assert!(l.unanswered_below(&[], at(99), 5), "above {above}");
    }
}

#[test]
fn a_withdrawn_loss_a_record_holds_is_answered_by_what_is_left_out_alone() {
    let recorded: Arc<[LostRange]> = [record(10, 10, 12), record(30, 30, 30)].into();
    let l = Latch::default();
    l.set_recorded(&recorded);
    let f = find(10, 12);
    l.note(std::slice::from_ref(&f));
    l.answer(l.found_ranges(), 5);
    let out = || {
        let left_out = l.left_out(&recorded, Served::AsMet);
        let spans = left_out.log().iter();
        spans.map(|(a, _)| a.sequence).collect::<Vec<_>>()
    };
    assert_eq!(out(), [10, 30]);
    l.withdraw(f.file_id);
    assert_eq!(out(), [30]);
    assert!(!l.unanswered_below(&recorded, at(99), 5), "alone");
    l.note(&[f]);
    assert_eq!(out(), [10, 30]);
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
