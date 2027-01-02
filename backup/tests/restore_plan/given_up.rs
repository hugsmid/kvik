//! Q-13889: a segment with no copy whose facts are kept elsewhere ends the restored log only where nothing copied
//! stands above it.

use kvik_files::record::Publish;

use super::*;

pub(super) fn compacted(file_id: u64, first: u64, last: u64) -> FileDescription {
    FileDescription {
        kind: kind::COMPACTED,
        class: FileClass::Current,
        generation: 0,
        file_id,
        range: Some(((0, first), (0, last))),
        hash: [0x80 | file_id as u8; 32],
        inputs: Vec::new(),
    }
}

pub(super) fn publish(h: &mut History, d: FileDescription) {
    h.push(Body::Publish(Publish {
        left_out: Vec::new(),
        layouts: Vec::new(),
        published: vec![d],
        retired: Vec::new(),
    }));
}

/// Segments 1, 2 and 4 copied, 3 (21 to 30) not.
fn one_uncopied() -> History {
    let mut h = gen0();
    h.seal(seg(0, 3, 21, 30)).seal(seg(0, 4, 31, 40)).copy(4);
    h
}

fn end(h: &History) -> RecordPosition {
    plan_of(h).record.restored_end
}

/// The losses the plan itself names, which carry the new generation's stamp.
fn named(p: &RestorePlan) -> Vec<(RecordPosition, RecordPosition, u64)> {
    let of = p.record.losses.iter().filter(|l| l.stamp.is_some());
    of.map(|l| {
        assert_eq!(l.cause, LossCause::LostInBucket);
        assert_eq!(l.stamp, Some(p.record.stamp));
        (l.first, l.last, l.file_id)
    })
    .collect()
}

#[test]
fn an_uncopied_segment_that_losses_cover_is_passed_and_named_by_them() {
    let mut h = one_uncopied();
    h.lose((0, 21), (0, 30));
    let p = plan_of(&h);
    assert_eq!(p.record.restored_end, (0, 40));
    assert_eq!(listed(&p), [1, 2, 4]);
    let ranges: Vec<_> = p.record.losses.iter().map(|l| (l.first, l.last)).collect();
    assert_eq!(ranges, [((0, 21), (0, 30))]);
    assert_eq!(named(&p), []);
}

#[test]
fn an_uncopied_segment_that_compacted_files_cover_is_passed_and_named_lost() {
    let mut h = one_uncopied();
    publish(&mut h, compacted(1, 1, 25));
    assert_eq!(end(&h), (0, 20), "part coverage is none");
    publish(&mut h, compacted(2, 26, 30));
    let p = plan_of(&h);
    assert_eq!(p.record.restored_end, (0, 40));
    assert_eq!(listed(&p), [1, 2, 4]);
    assert_eq!(named(&p), [((0, 21), (0, 30), 3)]);
}

#[test]
fn an_uncopied_segment_that_losses_and_compacted_files_cover_together_is_passed_and_named_lost() {
    let mut h = one_uncopied();
    publish(&mut h, compacted(1, 1, 25));
    h.lose((0, 26), (0, 30));
    let p = plan_of(&h);
    assert_eq!(p.record.restored_end, (0, 40));
    assert_eq!(listed(&p), [1, 2, 4]);
    assert_eq!(named(&p), [((0, 21), (0, 25), 3)]);
}

#[test]
fn an_uncopied_segment_that_losses_cover_in_part_ends_the_restored_log() {
    for (a, b) in [(21, 29), (22, 30)] {
        let mut h = one_uncopied();
        h.lose((0, a), (0, b));
        let p = plan_of(&h);
        assert_eq!(p.record.restored_end, (0, 20), "{a} to {b}");
        assert_eq!(named(&p), []);
    }
}

#[test]
fn a_covered_segment_with_nothing_copied_above_it_ends_the_restored_log() {
    let mut h = gen0();
    h.seal(seg(0, 3, 21, 30));
    publish(&mut h, compacted(1, 1, 30));
    let p = plan_of(&h);
    assert_eq!(p.record.restored_end, (0, 20));
    assert_eq!(named(&p), []);
    h.seal(seg(0, 4, 31, 40));
    assert_eq!(end(&h), (0, 20));
}

#[test]
fn a_run_of_covered_segments_below_a_copied_one_is_passed_and_each_is_named() {
    let mut h = gen0();
    h.seal(seg(0, 3, 21, 30))
        .seal(seg(0, 4, 31, 40))
        .seal(seg(0, 5, 41, 50))
        .copy(5);
    publish(&mut h, compacted(1, 21, 40));
    let p = plan_of(&h);
    assert_eq!(p.record.restored_end, (0, 50));
    assert_eq!(named(&p), [((0, 21), (0, 30), 3), ((0, 31), (0, 40), 4)]);
}

#[test]
fn a_covered_segment_with_no_copy_below_a_carried_end_is_passed_where_a_copied_one_stands_above_it()
{
    let of = |copied: &[u64], published: bool| {
        let mut h = History::new(1);
        let files = [
            (seg(0, 1, 1, 10), 1),
            (seg(0, 2, 11, 20), 2),
            (seg(0, 3, 21, 30), 3),
        ];
        let files: Vec<_> = files
            .into_iter()
            .filter(|f| copied.contains(&f.1))
            .collect();
        h.push(read_record((0, 30), &files).to_body());
        for id in (1..=3).filter(|i| !copied.contains(i)) {
            h.seal(seg(0, id, id * 10 - 9, id * 10));
        }
        if published {
            publish(&mut h, compacted(1, 1, 30));
        }
        plan(&input(&catalogue(&h.records()), &[]))
    };
    let p = of(&[1, 3], true).unwrap();
    assert_eq!(p.record.restored_end, (0, 30));
    assert_eq!(named(&p), [((0, 11), (0, 20), 2)]);
    let not_copied = |id| Err(PlanError::NotCopied { file: seg_ref(id) });
    assert_eq!(of(&[1, 3], false), not_copied(2));
    assert_eq!(of(&[1, 2], true), not_copied(3));
}

/// Its positions past the end that a restore took of its generation are set aside, so not this restore's loss.
#[test]
fn a_covered_segment_past_a_carried_end_is_not_named_lost() {
    let mut h = History::new(1);
    let files = [(seg(0, 1, 1, 10), 1), (seg(0, 2, 11, 20), 2)];
    h.push(read_record((0, 20), &files).to_body());
    h.seal(seg(0, 3, 21, 30)).seal(seg(1, 4, 1, 10)).copy(4);
    publish(&mut h, compacted(1, 21, 30));
    let p = plan_of(&h);
    assert_eq!(p.record.restored_end, (1, 10));
    assert_eq!(named(&p), []);
}
