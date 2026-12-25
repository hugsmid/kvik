use super::*;

/// Q-3207.
#[test]
fn commits_are_on_the_calling_thread_by_default_only_with_the_test_feature() {
    let on = cfg!(feature = "unstable-commit-on-caller-default");
    assert_eq!(LogConfig::default().commit_on_caller, on);
}

#[test]
fn the_bucket_warning_is_given_above_the_default_segment_size_only_and_names_the_ratio() {
    let mut log = LogConfig::default();
    assert_eq!(log.bucket_warning(), None);
    log.segment_size = 16 << 20;
    assert_eq!(log.bucket_warning(), None);
    log.segment_size = (64 << 20) + 4_096;
    assert!(log.bucket_warning().is_some());
    log.segment_size = 1 << 30;
    let w = log.bucket_warning().unwrap();
    assert!(w.contains("1073741824 bytes, 16.0 times"), "{w}");
}

#[test]
fn a_new_reader_config_has_no_scan_limit_and_no_scan_and_the_setters_set_them() {
    let c = ReaderConfig::new("d");
    assert_eq!((c.max_scan, c.scan_uncovered), (None, false));
    let c = c.max_scan(Some(7)).scan_uncovered(true);
    assert_eq!((c.max_scan, c.scan_uncovered), (Some(7), true));
}

#[test]
fn a_delivery_memory_below_64_kib_is_refused_and_64_kib_is_accepted() {
    let mut c = StoreConfig::new("d", "Etc/UTC");
    c.limits.delivery_memory = (64 << 10) - 1;
    assert!(c.validate().is_err());
    c.limits.delivery_memory = 64 << 10;
    assert!(c.validate().is_ok());
}

#[test]
fn a_time_of_a_config_is_taken_to_292_years_and_refused_a_nanosecond_past_it() {
    type Set = fn(&mut StoreConfig, Duration);
    let keys: [(&str, Set); 5] = [
        ("log.seal_interval", |c, d| c.log.seal_interval = d),
        ("log.mark_sync", |c, d| {
            c.log.mark_sync = MarkSync::Interval(d)
        }),
        ("limits.future_tolerance", |c, d| {
            c.limits.future_tolerance = d
        }),
        ("limits.default_lateness_bound", |c, d| {
            c.limits.default_lateness_bound = d
        }),
        ("scrub.period", |c, d| c.scrub.period = Some(d)),
    ];
    for (key, set) in keys {
        let mut c = StoreConfig::new("d", "Etc/UTC");
        set(&mut c, Duration::from_nanos(i64::MAX as u64));
        assert!(c.validate().is_ok(), "{key}");
        set(&mut c, Duration::from_nanos(i64::MAX as u64 + 1));
        let got = c.validate();
        assert!(matches!(got, Err(OpenError::Config { key: k, .. }) if k == key));
    }
}

#[test]
fn a_store_config_takes_65_536_consumers_and_no_more() {
    let mut c = StoreConfig::new("d", "Etc/UTC");
    c.limits.max_consumers = 65_536;
    assert!(c.validate().is_ok());
    c.limits.max_consumers += 1;
    assert!(c.validate().is_err());
}

/// Q-13446: the log reader would hold these at the bound without a word.
#[test]
fn a_reader_config_takes_the_lease_times_the_log_reader_keeps_and_no_longer() {
    let c = || ReaderConfig::new("d");
    let ns = Duration::from_nanos(1);
    assert!(
        c().lease_refresh(kvik_log::lease::LEASE_REFRESH)
            .validate()
            .is_ok()
    );
    assert!(
        c().lease_refresh(kvik_log::lease::LEASE_REFRESH + ns)
            .validate()
            .is_err()
    );
    assert!(
        c().cut_max_age(kvik_log::lease::LEASE_EXPIRY)
            .validate()
            .is_ok()
    );
    assert!(
        c().cut_max_age(kvik_log::lease::LEASE_EXPIRY + ns)
            .validate()
            .is_err()
    );
}

fn refused_key(repair: RepairConfig) -> Option<&'static str> {
    match StoreConfig::new("d", "Etc/UTC").repair(repair).validate() {
        Err(OpenError::Config { key, .. }) => Some(key),
        r => {
            r.unwrap();
            None
        }
    }
}

#[test]
fn a_suspect_after_of_0_is_refused_and_1_is_accepted() {
    let c = RepairConfig::default();
    assert_eq!(
        refused_key(c.suspect_after(0)),
        Some("repair.suspect_after")
    );
    assert_eq!(refused_key(c.suspect_after(1)), None);
}

#[test]
fn a_suspect_within_past_292_years_is_refused_and_the_longest_below_it_accepted() {
    let c = RepairConfig::default();
    let longest = Duration::from_nanos(i64::MAX as u64);
    assert_eq!(
        refused_key(c.suspect_within(longest + Duration::from_nanos(1))),
        Some("repair.suspect_within")
    );
    assert_eq!(refused_key(c.suspect_within(longest)), None);
}

#[test]
fn a_new_store_config_has_the_tree_on() {
    assert!(TreeConfig::default().enabled);
    assert!(StoreConfig::new("d", "Etc/UTC").tree.enabled);
}
