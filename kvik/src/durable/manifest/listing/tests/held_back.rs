use super::*;

#[test]
fn a_held_back_segment_listed_by_hand_leaves_no_segment_waiting() {
    LISTS.set(false);
    let r = rig("held-back");
    let w = r.open(true);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    r.seal(&w, id, 2);
    let mut l = by_hand(&r, &w);
    let report = Reports::default();
    l.report_to(report.clone());
    let waiting = || lock(&report).unlisted.waiting(&[], Default::default).files;
    let sealed = r.sealed_files().len();
    r.until("every description", || {
        l.next();
        l.pending.len() == sealed
    });
    let (first, lowest) = l.pending.pop_first().unwrap();
    l.step();
    assert_eq!(l.wait, Some(Wait::Description));
    assert_eq!(waiting(), sealed as u64);
    l.pending.insert(first, lowest);
    r.until("all listed", || {
        l.step();
        l.pending.is_empty()
    });
    assert_eq!(r.listed(&w.store_id).len(), sealed);
    assert_eq!(waiting(), 0);
    w.shutdown().unwrap();
    LISTS.set(true);
}
