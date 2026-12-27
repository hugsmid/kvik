//! Rows 7 to 9 of the self-repair matrix by hand on the store: the expected states are the
//! model's (`Model::scrub`, `Model::repair`), but for `SegmentDamaged`, which the store keeps while a damaged file
//! no batch of which survives is listed. Then what the driver shows of a store with a backup.

use super::*;
use crate::health::{Alert, Closed, CorruptionId, LossKind, LossReport, LossState};

const DAY: Duration = Duration::from_secs(24 * 3_600);

/// Overwrites every batch of `d`, so that the store loses what the model loses with a file.
pub(super) fn damage_whole(r: &Rig, w: &Writer, d: &FileDescription) {
    let p = segment_path(r, d);
    for (at, _, _) in super::loss::batches(r, w.store_id, d) {
        r.fs.poke(&p, at as usize, &[0; 16]);
    }
    assert!(super::loss::batches(r, w.store_id, d).is_empty());
}

/// The second listed segment: the first holds the series' definition.
fn middle(r: &Rig, store_id: &[u8; 16]) -> FileDescription {
    let mut all: Vec<_> = r
        .catalogue(store_id)
        .live()
        .map(|e| e.description.clone())
        .filter(|d| d.kind == kind::LOG_SEGMENT)
        .collect();
    all.sort_by_key(|d| d.file_id);
    all.swap_remove(1)
}

/// Reads the log whole, as a query for facts does.
fn read_all(w: &Writer) {
    w.reader().unwrap().with(|_, _| Ok(())).unwrap();
}

pub(super) fn data_lost(w: &Writer) -> Vec<LossReport> {
    let l = w.losses().into_iter();
    l.filter(|l| l.kind == LossKind::DataLost).collect()
}

/// The manifest shows the record before the slot is given back, which is when the alerts name it.
fn until_recorded(r: &Rig, w: &Writer) {
    r.until("recorded", || data_lost(w).iter().any(|l| l.recorded));
    r.until("named by its alert", || {
        let mut a = w.attention().into_iter();
        a.any(|a| matches!(a, Alert::Corruption(c) if c.loss.is_some()))
    });
}

fn reasons(w: &Writer) -> Vec<Reason> {
    match w.health() {
        Health::Ok => Vec::new(),
        Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => reasons,
        other => panic!("{other:?}"),
    }
}

/// The alert names the finding of `d`, and nothing else asks for a person.
fn alerts_only(w: &Writer, d: &FileDescription) {
    let a = w.attention();
    assert!(
        matches!(&a[..], [Alert::Corruption(c)]
            if matches!(c.id, CorruptionId::File { file_id, .. } if file_id == d.file_id)
                && c.loss == data_lost(w).first().map(|l| l.identity)),
        "{a:#?}"
    );
}

fn closings(w: &Writer) -> usize {
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let d = slot.wait().unwrap();
    d.appender().catalogue().closings().count()
}

/// The recorded loss is the whole of `d`, offered for the wait after its record, and closes when it passes, with
/// `kept` reasons left in health beside `SegmentDamaged`.
fn offered_then_closed(r: &Rig, w: &Writer, d: &FileDescription, kept: &[Reason]) {
    let l = data_lost(w);
    assert_eq!(l.len(), 1, "{l:#?}");
    let (a, z) = d.range.unwrap();
    let at = |p: (u32, u64)| Some(crate::Position::new(p.0, p.1));
    assert_eq!((l[0].first, l[0].last), (at(a), at(z)));
    let until = Timestamp(r.clock.wall().0 + DAY.as_nanos() as i64);
    assert_eq!(l[0].state, Some(LossState::AwaitingResend { until }));
    let q = w.resend_requests();
    assert_eq!(q.len(), 1);
    assert_eq!((Some(q[0].first), Some(q[0].last)), (l[0].first, l[0].last));
    let series: Vec<_> = q[0].series.iter().flatten().map(|s| s.0).collect();
    assert_eq!(series, [SeriesId(1)]);
    alerts_only(w, d);
    r.clock.advance(DAY - Duration::from_secs(1));
    w.tick();
    assert_eq!(closings(w), 0, "the wait has not passed");
    r.clock.advance(Duration::from_secs(1));
    assert!(w.resend_requests().is_empty());
    w.tick();
    let l = data_lost(w);
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].state, Some(LossState::Closed(Closed::ResendEnded)));
    assert_eq!(closings(w), 1);
    let file_id = d.file_id;
    let damaged = Reason::SegmentDamaged { file_id };
    assert_eq!(reasons(w), [kept, &[damaged]].concat());
    alerts_only(w, d);
}

#[test]
fn a_damaged_uncompacted_segment_is_recorded_offered_and_closed_at_the_wait() {
    let r = listed_store("row-7");
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    w.wait_scan();
    let d = middle(&r, &id);
    damage_whole(&r, &w, &d);
    read_all(&w);
    until_recorded(&r, &w);
    assert_eq!(quarantines(&r, &id, &d).len(), 1);
    offered_then_closed(&r, &w, &d, &[]);
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    w.wait_scan();
    let l = data_lost(&w);
    assert_eq!(l.len(), 1, "{l:#?}");
    assert_eq!(l[0].state, Some(LossState::Closed(Closed::ResendEnded)));
    alerts_only(&w, &d);
    w.acknowledge_losses(&[l[0].identity]).unwrap();
    assert_eq!(w.attention(), [], "seen with the loss it caused");
    w.shutdown().unwrap();
}

#[test]
fn a_damaged_segment_under_a_compacted_run_is_quarantined_with_an_alert_and_no_loss() {
    let r = listed_store("row-8");
    let w = r.open(Job::ReleaseOff);
    let id = w.store_id;
    r.until("caught up", || {
        r.clock.advance(Duration::from_secs(60));
        r.caught_up(&id)
    });
    w.wait_scan();
    let d = middle(&r, &id);
    damage_whole(&r, &w, &d);
    read_all(&w);
    r.until("quarantined", || quarantines(&r, &id, &d).len() == 1);
    for _ in 0..3 {
        r.clock.advance(DAY);
        w.settle_job().unwrap();
        w.tick();
    }
    assert!(data_lost(&w).is_empty(), "{:#?}", data_lost(&w));
    assert!(w.resend_requests().is_empty());
    assert_eq!(closings(&w), 0);
    assert_eq!(reasons(&w), []);
    alerts_only(&w, &d);
    w.shutdown().unwrap();
}

#[test]
fn damage_found_while_read_only_is_recorded_by_the_next_start_that_can_write() {
    let r = listed_store("row-9");
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    w.wait_scan();
    r.fs.fail_syncs(true);
    let reading = Reading::new(SeriesId(1), Timestamp(9), Value::Text("R-RO".into()));
    let refused = w.emit(&[reading], Intent::Normal, true);
    r.until("read-only", || {
        matches!(w.health(), Health::ReadOnly { .. })
    });
    let d = middle(&r, &id);
    damage_whole(&r, &w, &d);
    read_all(&w);
    drop(refused);
    let found = data_lost(&w);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].state, Some(LossState::Found));
    r.clock.advance(2 * DAY);
    w.tick();
    assert!(!data_lost(&w)[0].recorded);
    assert!(w.resend_requests().is_empty());
    let _ = w.shutdown();
    drop(w);
    r.fs.fail_syncs(false);
    assert!(quarantines(&r, &id, &d).is_empty());
    let w = r.open(Job::ListOnly);
    until_recorded(&r, &w);
    // A region the start met counts until the next one, recorded or not (Q-12742).
    let met = Reason::LocalDataUnreadable {
        readings: 0,
        deliveries: 0,
        evaluations: 0,
        regions: 1,
    };
    offered_then_closed(&r, &w, &d, &[met]);
    let Alert::Corruption(seen) = w.attention().remove(0) else {
        panic!("not a corruption");
    };
    w.acknowledge_corruptions(&[seen.id]).unwrap();
    assert_eq!(w.attention(), [], "the finding stands for its loss");
    w.shutdown().unwrap();
}

/// Q-12173.
#[test]
fn a_restored_unattached_store_shows_awaiting_operator_from_the_open() {
    use kvik_files::catalogue::Tier;
    use kvik_files::tier::{CopyVerified, DeepCopy};
    let r = listed_store("guard-open");
    let by_hand = ByHand::new();
    let w = r.open(Job::ListOnly);
    drop(by_hand);
    let d = middle(&r, &w.store_id);
    damage(&r, &d);
    let mut e = examine(&r, &w, &d);
    settle(&mut e, d.file_id);
    let copy = CopyVerified {
        file: d.clone(),
        tier: Tier::Deep,
        copy: DeepCopy {
            restatement: 0,
            size: 1,
            sha256: [7; 32],
        },
    };
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let at = r.clock.wall().0;
    slot.wait().unwrap().append(copy.to_body(), at).unwrap();
    drop(slot);
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    w.wait_scan();
    let state = |w: &Writer| data_lost(w)[0].state;
    assert!(matches!(state(&w), Some(LossState::AwaitingResend { .. })));
    r.clock.advance(DAY);
    assert_eq!(
        state(&w),
        Some(LossState::AwaitingOperator),
        "before a step"
    );
    w.tick();
    assert_eq!(state(&w), Some(LossState::AwaitingOperator));
    assert_eq!(closings(&w), 0);
    w.shutdown().unwrap();
}

/// Q-12744.
#[test]
fn a_loss_recorded_after_its_segments_finding_was_seen_alerts_by_itself() {
    use kvik_files::record::Body;
    let _by_hand = ByHand::new();
    let r = listed_store("seen-first");
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    let d = middle(&r, &id);
    damage(&r, &d);
    let mut e = examine(&r, &w, &d);
    settle(&mut e, d.file_id);
    alerts_only(&w, &d);
    let Alert::Corruption(finding) = w.attention().remove(0) else {
        panic!("not a corruption");
    };
    w.acknowledge_corruptions(&[finding.id]).unwrap();
    assert_eq!(w.attention(), []);
    let c = r.catalogue(&id);
    let mut l = c.losses().next().unwrap().log.clone().unwrap();
    let below = (l.first.0, l.first.1 - 1);
    (l.identity, l.first, l.last) = (below, below, below);
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let at = r.clock.wall().0;
    slot.wait().unwrap().append(Body::LostRange(l), at).unwrap();
    // The position before the segment's first is in no segment with a finding, so it counts by itself too (Q-12749).
    let mut a = w.attention();
    a.retain(|a| matches!(a, Alert::Corruption(_)));
    let range = CorruptionId::Range(crate::Position::new(below.0, below.1));
    assert!(
        matches!(&a[..], [Alert::Corruption(c)] if c.id == range),
        "{a:#?}"
    );
    w.shutdown().unwrap();
}
