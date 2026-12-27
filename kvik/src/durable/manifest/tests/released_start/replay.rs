//! A replay of a key whose segment was released, decided at the next start (spec §2.4, §3 Seeded start; Q-11597).

use super::executor::{appender, drive, later, releaser};
use super::executor_loss::{compact, one_compacted};
use super::*;
use kvik_log::directory::cadence::SERIES_INTERVAL;

/// Opens, replays the fact `text` at `t`, shuts down; returns whether the start was seeded and how many facts the
/// replay recorded.
pub(super) fn replay(r: &Rig, t: i64, text: &str) -> (bool, usize) {
    let (seeded, ack) = replay_ack(r, t, text);
    (seeded, ack.recorded())
}

fn replay_ack(r: &Rig, t: i64, text: &str) -> (bool, crate::types::Ack) {
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    let seeded = w.stats().ingest.start_seeded;
    let r0 = Reading::new(id, Timestamp(t), Value::Text(text.into()));
    let ack = match w.emit(&[r0], Intent::Normal, true).unwrap() {
        Emitted::Ready(a) => a,
        Emitted::Queued(mut q) => {
            let mut cx = Context::from_waker(Waker::noop());
            loop {
                if let Poll::Ready(x) = q.poll(&mut cx) {
                    break q.finish(x).unwrap();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    };
    w.shutdown().unwrap();
    (seeded, ack)
}

/// The lowest segment compacted (with the second when `both`), then released by the executor.
fn released(name: &str, both: bool) -> Rig {
    let (r, descs) = one_compacted(name);
    let mut a = appender(&r);
    if both {
        compact(&r, &mut a, &descs[1], 1);
    }
    drive(&mut releaser(), &mut a, &r, &later(&r));
    r
}

#[test]
fn an_unseeded_start_after_a_release_drops_a_replay_of_a_key_only_the_compacted_copy_holds() {
    let r = released("replay-unseeded", false);
    kvik_log::directory::void_series(&*r.config.env.fs, &r.dir).unwrap();
    assert_eq!(replay(&r, 0, "SEG-0"), (false, 0));
}

#[test]
fn a_seeded_start_after_a_release_drops_a_replay_of_a_key_only_the_compacted_copy_holds() {
    let r = released("replay-seeded", false);
    assert_eq!(replay(&r, 0, "SEG-0"), (true, 0));
}

#[test]
fn an_unseeded_start_claims_through_the_greatest_t_over_every_compacted_file_of_a_series() {
    let r = released("replay-unseeded-two", true);
    kvik_log::directory::void_series(&*r.config.env.fs, &r.dir).unwrap();
    assert_eq!(replay(&r, 10, "SEG-1"), (false, 0));
}

/// Three sealed segments, the lower two compacted in one run and released, the series directories voided.
fn released_in_one_run(name: &str) -> Rig {
    let (r, w, _) = sealed_store(name, 3);
    let gone = compact_and_release(&r, &w, 2, true);
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    kvik_log::directory::void_series(&*r.config.env.fs, &r.dir).unwrap();
    r
}

/// Three sealed segments, the lower two compacted and kept; `late` emitted at `t` 5 after the compaction; sealed
/// segment `which` cannot be opened and the series directories are gone.
fn torn(name: &str, which: usize, late: bool) -> Rig {
    let (r, w, id) = sealed_store(name, 3);
    compact_and_release(&r, &w, 2, false);
    if late {
        emit(&w, id, 5, "LATE");
    }
    emit(&w, id, 1_000, "ABOVE");
    w.shutdown().unwrap();
    drop(w);
    for p in r.fs.paths() {
        if p.starts_with(r.dir.join(kvik_log::registry::REGISTRY_DIR))
            || p.components().any(|c| c.as_os_str() == "derived")
        {
            r.fs.remove_file(&p).unwrap();
        }
    }
    let failed = sealed_names(&r)[which];
    r.fs.fail_opens(Some(&failed.to_string()));
    kvik_log::directory::void_series(&*r.config.env.fs, &r.dir).unwrap();
    r
}

#[test]
fn an_unseeded_start_drops_a_replay_of_the_least_t_but_one_of_a_two_segment_compaction() {
    let r = released_in_one_run("replay-one-run");
    assert_eq!(replay(&r, 1, "NEXT-0"), (false, 0));
}

#[test]
fn a_torn_start_drops_a_replay_of_a_key_only_the_compacted_copy_holds() {
    for which in [0, 1] {
        let r = torn(&format!("replay-torn-{which}"), which, false);
        assert_eq!(replay(&r, 0, "SEG-0"), (false, 0), "segment {which}");
    }
}

#[test]
fn a_torn_start_drops_a_replay_of_a_kept_log_key_below_the_compacted_latest() {
    for which in [0, 1] {
        let r = torn(&format!("replay-torn-late-{which}"), which, true);
        assert_eq!(replay(&r, 5, "LATE"), (false, 0), "segment {which}");
    }
}

fn durable(w: &Writer) -> kvik_log::writer::Position {
    w.log().as_ref().unwrap().stats().durable
}

/// Q-11941: seals the open segment and waits until the newest series directory reaches `durable`, so a seeded start
/// holds no key written below it in memory and must look each one up.
pub(super) fn await_series_directory(
    r: &Rig,
    w: &Arc<Writer>,
    durable: kvik_log::writer::Position,
) {
    let sealed = w.log().as_ref().unwrap().stats().sealed_segments;
    r.clock.advance(SEAL + Duration::from_secs(1));
    emit(w, define(w), 5_000, "SEAL");
    until("a segment sealed", || {
        r.clock.advance(Duration::from_millis(100));
        w.log().as_ref().unwrap().stats().sealed_segments > sealed
    });
    await_directory_through(r, w, durable);
}

/// Until the newest series directory reaches `at`, a position no later than the newest sealed segment's end.
pub(super) fn await_directory_through(r: &Rig, w: &Writer, at: kvik_log::writer::Position) {
    // The directory of the seal before may have been written this late.
    r.clock.advance(SERIES_INTERVAL);
    let id = w.store_id;
    let mut seen = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        seen = kvik_log::directory::read_latest(
            &*r.config.env.fs,
            &r.dir,
            kvik_log::directory::Family::Series,
            |b| kvik_log::directory::series::SeriesDirectory::decode(b, &id),
        )
        .ok()
        .flatten()
        .map(|(_, d)| d.through);
        if seen.is_some_and(|t| t >= at) {
            return;
        }
        r.clock.advance(Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("series directory through {seen:?}, not {at:?}");
}

#[test]
fn a_start_over_an_unopenable_sealed_segment_writes_no_series_directory_and_drops_a_replay_of_a_kept_log_key()
 {
    // Q-12175, Q-12290: a start that passes over the torn prefix writes no series directory, so every later start
    // reads the kept log whole and a replay of a kept-log key is still dropped.
    for which in [0, 1] {
        let r = torn(&format!("replay-torn-seeded-{which}"), which, false);
        let mut store_id = [0; 16];
        for round in 0..3 {
            let w = Writer::open(&r.config).unwrap();
            store_id = w.store_id;
            assert!(
                !w.stats().ingest.start_seeded,
                "segment {which} round {round}"
            );
            let id = define(&w);
            emit(&w, id, 2_000 + round, "MORE");
            w.shutdown().unwrap();
        }
        let directory = kvik_log::directory::read_latest(
            &*r.config.env.fs,
            &r.dir,
            kvik_log::directory::Family::Series,
            |b| kvik_log::directory::series::SeriesDirectory::decode(b, &store_id),
        );
        assert!(
            matches!(directory, Ok(None)),
            "segment {which}: {:?}",
            directory.map(|d| d.map(|(_, d)| d.through))
        );
        assert_eq!(replay(&r, 20, "SEG-2"), (false, 0), "segment {which}");
    }
}

#[test]
fn a_seeded_start_does_not_pass_over_an_unopenable_sealed_segment_no_compacted_file_covers() {
    let (r, w, id) = sealed_store("replay-uncovered-seeded", 3);
    let below = durable(&w);
    emit(&w, id, 1_000, "ABOVE");
    await_series_directory(&r, &w, below);
    w.shutdown().unwrap();
    drop(w);
    let failed = sealed_names(&r)[0];
    r.fs.fail_opens(Some(&failed.to_string()));
    let (seeded, ack) = replay_ack(&r, 20, "SEG-2");
    assert!(seeded);
    assert!(
        matches!(
            ack.outcomes[..],
            [crate::types::Outcome::Recorded {
                unchecked: true,
                ..
            }]
        ),
        "{:?}",
        ack.outcomes
    );
}

#[test]
fn a_seeded_start_over_a_covered_unopenable_sealed_segment_drops_a_replay_of_a_kept_log_key() {
    // Q-11701: the seeded start's lookups pass over the torn prefix the compacted files cover.
    for which in [0, 1] {
        let (r, w, id) = sealed_store(&format!("replay-seeded-torn-{which}"), 3);
        compact_and_release(&r, &w, 2, false);
        emit(&w, id, 5, "LATE");
        emit(&w, id, 1_000, "ABOVE");
        let below = durable(&w);
        await_series_directory(&r, &w, below);
        w.shutdown().unwrap();
        drop(w);
        let failed = sealed_names(&r)[which];
        r.fs.fail_opens(Some(&failed.to_string()));
        assert_eq!(replay(&r, 5, "LATE"), (true, 0), "segment {which}");
    }
}
