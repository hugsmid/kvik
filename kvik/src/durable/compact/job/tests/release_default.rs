use super::*;

const DAY: Duration = Duration::from_secs(24 * 3_600);

/// Q-7061, Q-4253: `log.release_after` is off unless set.
#[test]
fn release_is_off_until_log_release_after_is_set() {
    let on = StoreConfig::default().compaction(CompactionConfig::default().enabled(true));
    assert_eq!(on.log.release_after, None);
    assert_eq!(
        Settings::of(&on, true, 0).release_after,
        None,
        "no releaser"
    );
    let r = listed_store("release-default");
    let w = r.open(Job::On);
    let id = w.store_id;
    r.until("caught up", || r.caught_up(&id));
    let before = r.segments();
    for _ in 0..30 {
        r.clock.advance(DAY);
        w.settle_job().unwrap();
    }
    w.shutdown().unwrap();
    assert_eq!(r.segments(), before, "no segment released over 30 days");
    r.check(&id);
}

/// The manifest epochs the store's lease files name.
fn lease_epochs(r: &Rig, id: &[u8; 16]) -> Vec<u64> {
    kvik_log::lease::read_leases(&r.fs, &r.dir.join(kvik_log::store::LEASES_DIR), id)
        .unwrap()
        .into_iter()
        .filter_map(|(_, s)| s.map(|s| s.epoch))
        .collect()
}

/// Reader cuts design B-17: without the announce after the residence record the writer's reader keeps the epoch of
/// the start in its lease and the unlink waits for ever.
#[test]
fn the_round_after_a_residence_record_names_its_epoch_in_the_lease() {
    let r = listed_store("release-announce");
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.open(Job::Release);
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    let id = w.store_id;
    r.until("caught up", || {
        r.clock.advance(Duration::from_secs(60));
        r.caught_up(&id)
    });
    let own = w.reader().unwrap();
    own.refresh().unwrap();
    let before = r.segments();
    let job = w.job.clone().unwrap();
    r.clock.advance(2 * DAY);
    r.until("a segment released", || {
        r.clock.advance(Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(2));
        own.refresh().unwrap();
        lock(&job).release.released_segments > 0
    });
    assert!(
        r.segments().len() < before.len(),
        "unlinked while the store runs"
    );
    own.refresh().unwrap();
    let announced = w.published.epoch();
    assert!(
        lease_epochs(&r, &id).iter().all(|e| *e >= announced),
        "{:?} below {announced}",
        lease_epochs(&r, &id)
    );
    w.shutdown().unwrap();
}
