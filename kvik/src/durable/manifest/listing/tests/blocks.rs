//! The damaged segment that holds back the listing: when it is named, and that the listing goes on once it is listed.

use kvik_log::writer::Reason as LogReason;

use super::*;

#[test]
fn a_blocked_segment_is_named_only_when_its_check_failed() {
    let reasons = vec![
        LogReason::SegmentUnreadable { file_id: 2 },
        LogReason::SegmentDamaged { file_id: 5 },
        LogReason::SealBlocked { file_id: 7 },
    ];
    let named = |way: &[u64]| failed(reasons.clone(), || way.iter().copied().collect());
    assert_eq!(named(&[]), [5].into());
    assert_eq!(named(&[7]), [5].into());
    assert_eq!(
        named(&[5]),
        [].into(),
        "the mark's segment, or one on its way"
    );

    let sealed: BTreeSet<(u32, u64)> = [(0, 1), (0, 2), (0, 3), (1, 4), (1, 5)].into();
    let named = |damaged: &[u64], listed: &[u64]| {
        let damaged = damaged.iter().copied().collect();
        let u = Unlisted::of(&sealed, |id| listed.contains(&id), |_, id| id == 4);
        super::super::blocked(&u, &damaged)
    };
    assert_eq!(named(&[2, 3], &[1]), [(0, 2)].into(), "the lowest only");
    assert_eq!(named(&[3], &[1]), [].into(), "2 still waits");
    assert_eq!(named(&[2], &[]), [].into(), "1 is not listed yet");
    assert_eq!(
        named(&[1, 5], &[4]),
        [(0, 1), (1, 5)].into(),
        "each its own"
    );
    assert_eq!(named(&[5], &[]), [].into(), "4 is described and not listed");
    assert_eq!(named(&[2], &[1, 2, 3, 4, 5]), [].into());
}

/// A store of `n` sealed segments that no record lists, the lowest damaged, open with its own lister off.
fn damaged_lowest(r: &Rig, n: usize) -> (Arc<Writer>, SeriesId, (u32, u64)) {
    let w = r.open(false);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    for t in 1..=n as i64 {
        r.seal(&w, id, t);
    }
    w.shutdown().unwrap();
    drop(w);
    let first = r.sealed_files()[0];
    damage(r, first.0, first.1);
    r.seal.set(Duration::from_secs(3_600));
    let w = r.open(true);
    r.until("the start's description fails", || damaged(&w, first.1));
    (w, id, first)
}

fn naming(r: &Rig, w: &Writer) -> (Lister, Arc<Blocks>) {
    let mut l = by_hand(r, w);
    let blocks: Arc<Blocks> = Arc::default();
    l.name_blocks(blocks.clone());
    (l, blocks)
}

#[test]
fn a_damaged_segment_with_nothing_pending_is_named_once() {
    LISTS.set(false);
    let r = rig("nothing-pending");
    let (w, id, first) = damaged_lowest(&r, 1);
    let (mut l, blocks) = naming(&r, &w);
    let way = || w.log().as_ref().unwrap().watch().on_way();
    if way().contains(&first.1) {
        assert_eq!(l.next(), Next::Idle, "the mark's segment is never named");
        emit(&w, id, 2, "R-0002");
        r.until("the mark in the next segment", || !way().contains(&first.1));
    }
    assert_eq!(l.next(), Next::Device(0));
    assert!(l.pending.is_empty());
    let held = slot(&w).wait().unwrap();
    l.step();
    assert_eq!(blocks.named(), [], "the slot was held");
    drop(held);
    assert_eq!(l.next(), Next::Idle);
    assert_eq!(l.next(), Next::Device(0));
    l.step();
    assert_eq!(blocks.named(), [first]);
    for _ in 0..5 {
        assert_eq!(l.next(), Next::Idle, "one look for each change");
    }
    assert!(l.stuck());
    w.shutdown().unwrap();
    LISTS.set(true);
}

fn by_hand_en_route(w: &Writer) -> bool {
    w.log().as_ref().unwrap().watch().en_route()
}

#[test]
fn the_lister_goes_on_once_the_blocked_segment_is_listed() {
    LISTS.set(false);
    let r = rig("goes-on");
    let (w, _, first) = damaged_lowest(&r, 3);
    let (mut l, blocks) = naming(&r, &w);
    r.until("every description taken", || {
        if l.next() != Next::Idle {
            l.step();
        }
        !by_hand_en_route(&w) && l.pending.len() + 1 == r.sealed_files().len()
    });
    assert_eq!(l.next(), Next::Idle);
    assert_eq!(l.wait, Some(Wait::Description));
    assert_eq!(blocks.named(), [first]);
    assert!(r.listed(&w.store_id).is_empty());

    let described = FileDescription {
        range: Some(((first.0, 1), (first.0, 1))),
        ..desc(first.0, first.1)
    };
    let mut d = slot(&w).wait().unwrap();
    d.append(Body::Sealed(vec![described]), 10).unwrap();
    blocks.listed(first);
    drop(d);
    assert_eq!(l.next(), Next::Device(0));
    l.step();
    assert_eq!(r.listed(&w.store_id).len(), r.sealed_files().len());
    assert_eq!(blocks.named(), []);
    // The reason stays until the writer stops: it is no block again.
    assert!(damaged(&w, first.1));
    r.until("idle", || {
        let n = l.next();
        if n != Next::Idle {
            l.step();
        }
        n == Next::Idle
    });
    assert_eq!(blocks.named(), []);
    w.shutdown().unwrap();
    LISTS.set(true);
}
