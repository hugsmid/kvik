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

/// The epoch the store reader's own lease names; panics when it has none, so an assertion cannot pass on nothing.
pub(super) fn own_lease_epoch(
    r: &Rig,
    id: &[u8; 16],
    reader: &crate::durable::reader::DurableReader,
) -> u64 {
    let own = reader.lease_id().expect("the store reader has a lease");
    kvik_log::lease::read_leases(&r.fs, &r.dir.join(kvik_log::store::LEASES_DIR), id)
        .unwrap()
        .into_iter()
        .find(|(l, _)| *l == own)
        .and_then(|(_, s)| s)
        .expect("the store reader's lease file is valid")
        .epoch
}

/// Reader cuts design B-17: without the announce after the residence record the writer's reader keeps the epoch of
/// the start in its lease and the unlink waits for ever. The quick path keeps the superseded cut until the view is
/// half a lease old (N1), hence the clock step.
#[test]
fn a_residence_record_reaches_the_store_readers_lease_within_half_a_lease() {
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
    let announced = w.published.epoch();
    own.refresh().unwrap();
    r.clock
        .advance(super::super::super::super::READER_LEASE / 2 + Duration::from_secs(60));
    own.refresh().unwrap();
    let held = own_lease_epoch(&r, &id, &own);
    assert!(held >= announced, "{held} below {announced}");
    w.shutdown().unwrap();
}

/// Q-7485: the job hands the latch's damaged holders to the executor, so a release with every holder damaged
/// unlinks nothing.
#[test]
fn a_release_with_every_holder_marked_damaged_unlinks_nothing_as_the_job_runs() {
    let r = listed_store("release-damaged-holders");
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.open(Job::Release);
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    let id = w.store_id;
    r.until("caught up", || {
        r.clock.advance(Duration::from_secs(60));
        r.caught_up(&id)
    });
    for file_id in 0..256 {
        w.latch
            .mark_damaged((0, file_id), "marked by the test".into());
    }
    let own = w.reader().unwrap();
    own.refresh().unwrap();
    let before = r.segments();
    let job = w.job.clone().unwrap();
    r.clock.advance(2 * DAY);
    r.until("the release held by a damaged holder", || {
        r.clock.advance(Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(2));
        own.refresh().unwrap();
        let st = lock(&job).release.clone();
        assert_eq!(st.released_segments, 0);
        st.awaiting_why
            .as_deref()
            .is_some_and(|w| w.starts_with("HolderNotLive"))
    });
    assert_eq!(lock(&job).release.released_segments, 0);
    assert_eq!(r.segments(), before);
    w.shutdown().unwrap();
}
