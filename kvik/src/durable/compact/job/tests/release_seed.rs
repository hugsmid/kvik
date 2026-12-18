use kvik_log::directory::cadence::SERIES_INTERVAL;

use super::*;
use crate::durable::LOG_ON_ENV_CLOCK;

const DAY: Duration = Duration::from_secs(24 * 3_600);
/// Job retries of the clock per look: under half the store reader's lease refresh (`start.rs`), so a look never
/// skips a lease turn, and the hold the release waits out takes tens of looks rather than thousands.
const LOOK: u32 = 15;

/// Steps the job until nothing is due, as the maintenance thread does without its idle recheck on wall time.
fn drive(task: &mut Shared) {
    while task.next() != Next::Idle {
        task.step();
    }
}

fn registry_through(r: &Rig, id: &[u8; 16]) -> u64 {
    kvik_log::registry::read_latest(&r.fs, &r.dir, id)
        .unwrap()
        .map_or(0, |(_, f)| f.through)
}

/// Q-10196: in a running store that appends to a fixed set of series, the registry file lags the sealed segments
/// (the seed a release checks, §7 Release) only until the next series directory, one interval of the log's clock
/// later; release then runs to the floor in the same process.
#[test]
fn the_registry_file_follows_sealed_segments_within_one_series_interval_and_release_runs_on() {
    let r = rig("release-seed-running");
    LOG_ON_ENV_CLOCK.set(true);
    let w = r.open(Job::Release);
    LOG_ON_ENV_CLOCK.set(false);
    let id = w.store_id;
    let stats = || w.log().as_ref().unwrap().stats();
    let series = define(&w);
    emit(&w, series, 0);
    let mut stepped = Duration::ZERO;
    for t in 1..=4 {
        let before = stats().sealed_segments;
        emit(&w, series, t);
        r.until("a segment sealed", || {
            stepped += SEAL;
            r.clock.advance(SEAL);
            stats().sealed_segments > before
        });
        if t == 1 {
            let first = stats().durable.sequence;
            // The directory work retries on the log's clock (at most a seal apart), so a frozen clock can hold it.
            r.until("the first series directory", || {
                stepped += SEAL;
                r.clock.advance(SEAL);
                registry_through(&r, &id) >= first
            });
        }
    }
    let last = stats().durable.sequence;
    let sealed = stats().sealed_segments;
    std::thread::sleep(Duration::from_millis(100));
    assert!(stepped < SERIES_INTERVAL);
    assert!(registry_through(&r, &id) < last, "lags within the interval");
    r.clock.advance(SERIES_INTERVAL);
    r.until("the registry file covers every sealed segment", || {
        registry_through(&r, &id) >= last
    });
    assert_eq!(stats().sealed_segments, sealed);
    r.until("caught up", || {
        r.clock.advance(Duration::from_secs(60));
        r.caught_up(&id)
    });
    let job = w.job.clone().unwrap();
    let mut task = Shared(w.job_task.clone().unwrap());
    r.clock.advance(2 * DAY);
    r.until("released to the floor", || {
        for _ in 0..LOOK {
            r.clock.advance(RETRY);
            drive(&mut task);
        }
        lock(&job).release.released_segments + 1 >= sealed
    });
    assert_eq!(r.segments().len(), 1);
    let reader = w.reader().unwrap();
    reader.refresh().unwrap();
    reader.find_losses().unwrap();
    w.shutdown().unwrap();
}
