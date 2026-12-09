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
