//! I-7 (3.3): at any point of ingest, seal, upload, release and kill, a drill from a copy of the bucket ends at or
//! above the last position of every segment unlinked so far.

use super::*;
use crate::durable::LOG_ON_ENV_CLOCK;

fn open_release(r: &Rig) -> Store {
    LOG_ON_ENV_CLOCK.set(true);
    let s = open_with(r, |c| {
        let mut c = compaction_on(c);
        c.log.release_after = Some(Duration::from_secs(60));
        c
    });
    LOG_ON_ENV_CLOCK.set(false);
    *lock(&w(&s).backup.tuning) = fast();
    s
}

/// The last position of each released segment no longer on the device.
fn unlinked(r: &Rig, s: &Store) -> Vec<(u32, u64)> {
    let c = catalogue(s);
    c.released()
        .keys()
        .filter_map(|f| c.file(*f))
        .filter(|e| {
            matches!(r.fs.open(&segment_path(&e.description), OpenMode::Read),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        })
        .filter_map(|e| e.description.range.map(|(_, last)| last))
        .collect()
}

/// Restores a copy of `sink` into a fresh directory and checks it ends at or above every unlinked segment.
fn drill(r: &Rig, sink: &MemSink, gone: &[(u32, u64)], n: &mut u32, seen: &mut usize) {
    if gone.len() <= *seen {
        return;
    }
    *seen = gone.len();
    let copy = Arc::new(MemSink::new());
    for (k, v) in sink.objects() {
        copy.set(&k, &v);
    }
    *n += 1;
    let dir = format!("/drill-{n}");
    let end = r
        .restore(&dir, copy)
        .unwrap_or_else(|e| panic!("drill {n}: {e}"));
    for &(g, q) in gone {
        assert!(
            (end.generation, end.sequence) >= (g, q),
            "drill {n} ends at {end:?}, below the unlinked segment ending at ({g}, {q})"
        );
    }
}

/// One schedule: `rounds` of ingest and seal with release steps; the sink dies at operation `kill` and the store
/// restarts at round `restart`. Returns the drills run.
fn schedule(rounds: u32, kill: u64, restart: u32) -> u32 {
    let r = Rig::new();
    // A definition waits for its commit, which the test clock never brings under `LOG_ON_ENV_CLOCK`.
    let s = open(&r);
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    shut(s);
    let mut s = open_release(&r);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    sink.kill_at(Some(kill));
    let (mut drills, mut seen) = (0, 0);
    for round in 0..rounds {
        for i in 0..4 {
            emit(&s, a, i64::from(round) * 10 + i, i as f64);
        }
        r.seal(&s, SRC);
        if round == restart {
            shut(s);
            sink.kill_at(None);
            s = open_release(&r);
            attach(&s, sink.clone()).unwrap();
        }
        for _ in 0..4 {
            r.clock.advance(Duration::from_secs(600));
            s.tick().unwrap();
            crate::durable::restore::open_tests::settle(&s);
            drill(&r, &sink, &unlinked(&r, &s), &mut drills, &mut seen);
        }
    }
    // The uploads run on their own thread: step on until a drill has followed an unlink, or a wall minute passes.
    let deadline = Instant::now() + Duration::from_secs(60);
    while drills == 0 && Instant::now() < deadline {
        r.clock.advance(Duration::from_secs(600));
        s.tick().unwrap();
        crate::durable::restore::open_tests::settle(&s);
        drill(&r, &sink, &unlinked(&r, &s), &mut drills, &mut seen);
        std::thread::sleep(Duration::from_millis(1));
    }
    shut(s);
    drills
}

// Each case is a full six-round schedule (~6-8 s, flat); the macro lets PROPTEST_CASES override any per-test
// count, so a direct runner caps it (Q-12390).
#[test]
fn a_drill_at_any_point_ends_at_or_above_every_unlinked_segment() {
    use proptest::test_runner::{Config, TestRunner};
    let cases = Config::default().cases.clamp(8, 32);
    let mut runner = TestRunner::new(Config {
        cases,
        ..Config::default()
    });
    runner
        .run(&(0u64..200, 0u32..6), |(kill, restart)| {
            proptest::prop_assert!(schedule(6, kill, restart) > 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn an_unkilled_schedule_unlinks_and_a_drill_covers_it() {
    assert!(schedule(6, u64::MAX, u32::MAX) > 0);
}

#[test]
fn a_kill_at_op_121_with_a_restart_at_round_0_still_drills_above_every_unlinked_segment() {
    schedule(6, 121, 0);
}
