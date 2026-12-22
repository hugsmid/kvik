//! A step that does not come back is a stall, of the uploads and of the check they wait behind (Q-13167).

use super::*;

const AFTER: Duration = Duration::from_secs(3_600);

fn stalled(r: &Rig, s: &Store) -> bool {
    use crate::env::Clock;
    let now = Duration::from_nanos(r.clock.monotonic().0);
    w(s).backup.gauge.read(now).stalled
}

/// With a call of the running step held: no stall just below `stall_after`, one from it on, since the step began, and
/// none once the call is answered.
fn stalls_until_answered(r: &Rig, s: &Store, sink: &Watch) {
    use crate::env::Clock;
    sink.wait_held();
    let shared = w(s).backup.shared().unwrap();
    let began = lock(&shared).step_since.unwrap();
    let ran = Duration::from_nanos(r.clock.monotonic().0) - began;
    let since = Timestamp(r.clock.wall().0 - i64::try_from(ran.as_nanos()).unwrap());
    let tick = Duration::from_nanos(1);
    r.clock.advance(AFTER - tick - ran);
    assert_eq!((backup_reason(s), stalled(r, s)), (None, false));
    r.clock.advance(tick);
    let Some(Reason::BackupStalled {
        since: at, error, ..
    }) = backup_reason(s)
    else {
        panic!("no stall");
    };
    assert_eq!((at, stalled(r, s)), (since, true));
    assert!(error.contains("without an answer"), "{error}");
    sink.free();
    until("the stall never ended", || backup_reason(s).is_none());
    assert!(!stalled(r, s));
}

#[test]
fn a_step_that_runs_past_stall_after_is_a_stall_until_it_returns() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 4, 2);
    let sink = Arc::new(Watch::default());
    sink.hold(Op::Put, &keys(&s).logs_prefix());
    attach(&s, sink.clone()).unwrap();
    stalls_until_answered(&r, &s, &sink);
    wait_idle(&s);
    shut(s);
}

#[test]
fn a_step_of_the_bucket_check_that_runs_past_stall_after_is_a_stall_until_it_returns() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 4, 2);
    let sink = Arc::new(Watch::default());
    sink.hold(Op::Get, &keys(&s).logs_prefix());
    attach(&s, sink.clone()).unwrap();
    stalls_until_answered(&r, &s, &sink);
    pass_after(&s, &BucketCheckStats::default());
    shut(s);
}
