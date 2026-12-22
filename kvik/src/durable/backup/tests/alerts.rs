//! `Alert::BackupFailed` and the fault of a retired store (repair-85c 2.7, Q-12746).

use super::*;
use crate::Fault;
use crate::health::Alert;

fn failed_since(s: &Store) -> Option<Timestamp> {
    let alerts = s.attention();
    match &alerts[..] {
        [] => None,
        [Alert::BackupFailed { since }] => Some(*since),
        _ => panic!("{alerts:?}"),
    }
}

#[test]
fn a_superseded_store_alerts_its_fault_and_no_backup_failure() {
    let r = Rig::new();
    let s = open(&r);
    let sink = MemSink::new();
    sink.set(&Keys::new([9; 16]).store(), b"x");
    assert!(attach(&s, sink).is_err());
    assert!(failed_since(&s).is_some());
    w(&s).supersede(3);
    assert_eq!(
        s.attention(),
        [Alert::Fault(Fault::Superseded { generation: 3 })]
    );
}

#[test]
fn a_stalled_backup_alerts_since_the_stall_began() {
    let r = Rig::new();
    let s = open(&r);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    sink.kill_at(Some(sink.ops()));
    ingest(&r, &s, 2, 2);
    until("uploads never failed", || {
        lock(&w(&s).backup.shared().unwrap())
            .progress
            .failing_since
            .is_some()
    });
    assert_eq!(failed_since(&s), None, "failing is not yet stalled");
    let began = r.clock.wall();
    r.clock.advance(Duration::from_secs(3_600));
    let Some(Reason::BackupStalled { since, .. }) = backup_reason(&s) else {
        panic!("not stalled");
    };
    assert!(since <= began);
    assert_eq!(failed_since(&s), Some(since));
    sink.kill_at(None);
    until("the alert never ended", || failed_since(&s).is_none());
    shut(s);
}

#[test]
fn a_refused_backup_alerts_since_the_first_refusal_until_an_attach_passes() {
    let r = Rig::new();
    let s = open(&r);
    let sink = Arc::new(MemSink::new());
    let other = Keys::new([9; 16]).store();
    sink.set(&other, b"x");
    let first = r.clock.wall();
    assert!(attach(&s, sink.clone()).is_err());
    assert_eq!(failed_since(&s), Some(first));
    r.clock.advance(Duration::from_secs(60));
    assert!(attach(&s, sink.clone()).is_err());
    assert_eq!(failed_since(&s), Some(first));
    sink.remove(&other);
    attach(&s, sink).unwrap();
    assert_eq!(failed_since(&s), None);
    wait_idle(&s);
    shut(s);
}

#[test]
fn a_store_with_no_backup_never_alerts_backup_failed() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 2, 2);
    r.clock.advance(Duration::from_secs(90 * 24 * 3_600));
    assert_eq!(s.attention(), []);
    shut(s);
}
