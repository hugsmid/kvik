//! The compactor's one lease table is stamped on one clock and one boot id (Q-7835, Q-7095).

use kvik_log::fs::OpenMode;
use kvik_log::reader::{LogReader, ReaderConfig};
use kvik_log::store::{LEASES_DIR, read_descriptor};

use kvik_files::appender::{Appender, Opened};

use super::merges::{open_on_clock, retired_on_disk, three_runs, tick};
use super::*;

const BOOT: [u8; 16] = [0x44; 16];

fn compactor(
    r: &Rig,
    store_id: [u8; 16],
    boot_id: [u8; 16],
    engine: &ManualClock,
    clock: Arc<dyn Clock>,
) -> Compactor {
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let ctx = Handle::default();
    Compactor::new(Parts {
        lister: Lister::new(ctx.clone(), fs.clone(), r.dir.join(LOG_DIR), clock.clone()),
        ctx,
        fs,
        dir: r.dir.clone(),
        store_id,
        generation: 1,
        clock,
        engine: Arc::new(crate::env::SystemClock::default()),
        set_aside: Arc::new(SetAside::new(vec![])),
        env_clock: Arc::new(engine.clone()),
        boot_id,
        latch: Arc::default(),
        gauge: Default::default(),
        copy: crate::durable::repair_copy::Shared::unset(),
        settings: Settings {
            enabled: true,
            run_bytes: 1,
            memory: 32 << 20,
            held: false,
            disk_critical: 100,
            disk_low: (0, 0),
            segment_size: 1_000,
            started: 0,
            release_after: None,
            upper: false,
            size_cap: crate::durable::compact::merge::SIZE_CAP,
        },
    })
}

/// Retirement looks at a live reader's lease, then the release step looks a second later on the engine clock,
/// whose origin is two hours before the store's open; true if the lease file is still there. The table is this
/// boot's.
fn lease_survives_both_looks(reader_boot: [u8; 16]) -> bool {
    let r = listed_store(&format!("lease-clock-{}", reader_boot[0]));
    let store_id = read_descriptor(&r.fs, &r.dir).unwrap().store_id;
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let clock: Arc<dyn Clock> = Arc::new(kvik_log::writer::SystemClock::default());
    let mut log = LogReader::open(ReaderConfig::new(
        &r.dir,
        fs,
        clock,
        Some(reader_boot),
        [0x33; 16],
    ))
    .unwrap();
    log.refresh().unwrap();
    let engine = ManualClock::new(Timestamp(0));
    engine.advance(Duration::from_secs(7_200));
    let clock: Arc<dyn Clock> = Arc::new(kvik_log::writer::SystemClock::default());
    let mut job = compactor(&r, store_id, BOOT, &engine, clock);
    assert!(job.scan_leases());
    engine.advance(Duration::from_secs(1));
    let now = Duration::from_nanos(job.env_clock.monotonic().0);
    let removed = job
        .leases
        .scan(&r.fs, &r.dir.join(LEASES_DIR), &store_id, now)
        .unwrap();
    removed.is_empty() && r.fs.open(log.lease_path(), OpenMode::Read).is_ok()
}

#[test]
fn retirement_and_the_release_step_age_a_live_lease_on_one_clock_and_keep_it() {
    assert!(lease_survives_both_looks(BOOT));
}

#[test]
fn the_lease_table_carries_the_boot_id_so_a_lease_of_another_boot_is_void() {
    assert!(!lease_survives_both_looks([0x55; 16]));
}

/// A live lease older than a merge's retiring record keeps the retired inputs through `retire()` itself, with the
/// log clock ten hours past the engine clock, the lease first seen at the engine's two hours; a step that aged the lease on the log clock would start a read-back.
#[test]
fn retire_keeps_a_retired_input_a_live_lease_holds_with_the_log_clock_far_from_the_engine_clock() {
    let r = three_runs("lease-clock-retire");
    let store_id = read_descriptor(&r.fs, &r.dir).unwrap().store_id;
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let mut log = LogReader::open(ReaderConfig::new(
        &r.dir,
        fs,
        Arc::new(kvik_log::writer::SystemClock::default()),
        Some(BOOT),
        [0x33; 16],
    ))
    .unwrap();
    log.refresh().unwrap();
    let lease =
        r.fs.read(log.lease_path())
            .expect("the reader's lease file");
    let w = open_on_clock(&r).unwrap();
    let job = w.job.clone().unwrap();
    r.until("merged", || {
        tick(&r);
        lock(&job).merges >= 1
    });
    w.shutdown().unwrap();
    assert!(retired_on_disk(&r, &store_id) > 0);
    if r.fs.open(log.lease_path(), OpenMode::Read).is_err() {
        let f = r.fs.open(log.lease_path(), OpenMode::CreateNew).unwrap();
        f.write_at(&lease, 0).unwrap();
        f.sync_all().unwrap();
    }

    let Opened::Ready(mut a) = Appender::open(&r.fs, &r.dir, store_id, 0).unwrap() else {
        panic!("a corrupt record");
    };
    let last = a.catalogue().last_epoch();
    a.settle(last, 0).unwrap();
    let c = a.catalogue().clone();

    let engine = ManualClock::new(Timestamp(0));
    engine.advance(Duration::from_secs(7_200));
    let log_clock = Arc::new(Stepping::default());
    let mut compactor = compactor(&r, store_id, BOOT, &engine, log_clock.clone());
    log_clock
        .now
        .store(36_000 * 1_000_000_000, std::sync::atomic::Ordering::SeqCst);
    // Past the retiring record's grace hour, so only the lease keeps the input.
    log_clock
        .wall
        .store(i64::MAX / 2, std::sync::atomic::Ordering::SeqCst);
    assert!(compactor.scan_leases());
    let (step, _) = compactor.retire(&c, &a);
    assert!(
        matches!(step, Retired::Waiting(_)),
        "{step:?}: the lease holds the input"
    );
    assert!(r.fs.open(log.lease_path(), OpenMode::Read).is_ok());
    assert!(retired_on_disk(&r, &store_id) > 0);
}
