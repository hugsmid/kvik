//! The pressure flag's hold as the status file shows it (the query design's Q-8304, Q-8330; `format.md` A.18).
mod dirs_rig;

use dirs_rig::*;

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
