//! The pressure flag's hold as the status file shows it (the query design's Q-8304, Q-8330; `format.md` A.18).
mod dirs_rig;

use dirs_rig::*;
use kvik_log::directory::status::reason;

fn status(r: &Rig) -> (u64, bool, Option<i64>) {
    let (f, s) = read_latest(&r.fs, &dir(), Family::Status, |b| {
        StatusFile::decode(b, &STORE_ID)
    })
    .unwrap()
    .unwrap();
    (f.file_id, s.pressure, s.pressure_since)
}

#[test]
fn a_flapping_pressure_signal_writes_the_status_file_once_until_a_whole_hold_without_it() {
    let mut r = Rig::new(cfg());
    r.settle();
    let (first, flag, since) = status(&r);
    assert_eq!((flag, since), (false, None));
    for i in 0..40 {
        *r.hook.pressure.lock().unwrap() = i % 2 == 0;
        r.clock.advance(Duration::from_secs(1));
        r.run();
    }
    let (held, flag, since) = status(&r);
    assert_eq!(held, first + 1, "one write for the whole flap");
    assert!(flag);
    assert!(since.is_some_and(|t| t > 0));
    *r.hook.pressure.lock().unwrap() = false;
    for _ in 0..58 {
        r.clock.advance(Duration::from_secs(1));
        r.run();
        assert!(status(&r).1, "held for a whole interval");
    }
    r.clock.advance(Duration::from_secs(3));
    r.run();
    let (cleared, flag, since) = status(&r);
    assert!(cleared > held);
    assert_eq!((flag, since), (false, None));
}

fn reasons(r: &Rig) -> (u64, Vec<u16>) {
    let (f, s) = read_latest(&r.fs, &dir(), Family::Status, |b| {
        StatusFile::decode(b, &STORE_ID)
    })
    .unwrap()
    .unwrap();
    (f.file_id, s.reasons)
}

/// One look, a second after the last.
fn look(r: &mut Rig) {
    r.clock.advance(Duration::from_secs(1));
    r.run();
}

/// A look during an ingest wait, then a loss: the level and the held pressure flag are the same before and after.
#[test]
fn a_reason_that_comes_while_the_level_and_the_pressure_stay_is_in_the_file_at_the_next_look() {
    let mut r = Rig::new(cfg());
    r.settle();
    *r.hook.health.lock().unwrap() = health::DEGRADED;
    *r.hook.pressure.lock().unwrap() = true;
    *r.hook.reasons.lock().unwrap() = vec![reason::INGEST_WAITING];
    look(&mut r);
    let (first, named) = reasons(&r);
    assert_eq!(named, [reason::INGEST_WAITING]);
    *r.hook.pressure.lock().unwrap() = false;
    *r.hook.reasons.lock().unwrap() = vec![reason::DATA_LOST];
    look(&mut r);
    assert_eq!(reasons(&r), (first + 1, vec![reason::DATA_LOST]));
    assert!(status(&r).1, "the flag is held");
}

#[test]
fn a_reason_that_comes_and_goes_while_the_level_stays_writes_the_status_file_once_an_interval() {
    let mut r = Rig::new(cfg());
    r.settle();
    *r.hook.health.lock().unwrap() = health::DEGRADED;
    *r.hook.reasons.lock().unwrap() = vec![reason::DATA_LOST];
    look(&mut r);
    let (first, _) = reasons(&r);
    let both = vec![reason::DATA_LOST, reason::TREE_BEHIND];
    for i in 0..40 {
        *r.hook.reasons.lock().unwrap() = both[..1 + (i + 1) % 2].to_vec();
        look(&mut r);
        assert_eq!(reasons(&r), (first + 1, both.clone()));
    }
    for _ in 0..19 {
        look(&mut r);
        assert_eq!(reasons(&r).0, first + 1, "not before the interval");
    }
    look(&mut r);
    look(&mut r);
    assert_eq!(reasons(&r), (first + 2, vec![reason::DATA_LOST]));
}
