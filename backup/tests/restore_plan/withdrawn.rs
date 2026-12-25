//! A restore from a store that withdrew a log segment (`format.md` A.14 `0x2B`).

use kvik_files::withdrawn::SegmentWithdrawn;

use super::*;

fn withdraw(d: FileDescription) -> Body {
    SegmentWithdrawn {
        file: d,
        finding: None,
    }
    .to_body()
}

/// Three copied segments, the middle one recorded lost.
fn middle_lost() -> History {
    let mut h = gen0();
    h.seal(seg(0, 3, 21, 30)).copy(3).lose((0, 11), (0, 20));
    h
}

#[test]
fn a_plan_from_records_with_a_withdrawal_names_no_object_for_it_and_bridges_the_hole() {
    let mut h = middle_lost();
    h.push(withdraw(seg(0, 2, 11, 20)));
    let p = plan_of(&h);
    assert_eq!(listed(&p), vec![1, 3]);
    assert_eq!(p.fetch, p.record.files);
    assert_eq!(p.record.restored_end, (0, 30));
    let dst = restored(&p);
    assert!(dst.file(seg_ref(2)).is_none());
    let l = dst.loss((0, 11)).and_then(|l| l.log.as_ref());
    let l = l.expect("the loss is carried");
    assert_eq!((l.first, l.last), ((0, 11), (0, 20)));
}

#[test]
fn records_from_before_the_withdrawal_still_name_the_object() {
    let p = plan_of(&middle_lost());
    assert_eq!(listed(&p), vec![1, 2, 3]);
    assert_eq!(p.fetch, p.record.files);
    assert_eq!(p.record.restored_end, (0, 30));
}
