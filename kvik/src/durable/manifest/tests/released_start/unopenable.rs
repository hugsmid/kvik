//! Q-7525, Q-7645: an unseeded start over a sealed segment that cannot be opened takes it as a torn prefix.

use super::*;
use crate::config::ReaderConfig;
use crate::health::{Health, Reason};
use crate::read::View;
use crate::store::Reader;
use crate::time::TimeRange;

/// A store of three sealed segments, the lowest two compacted but not released, with no series directory or
/// registry file, and opens of sealed segment `which` (lowest first) failing; returns that segment's file id.
fn unopenable_store(name: &str, compacted: bool, which: usize) -> (Rig, SeriesId, u64) {
    let (r, w, id) = sealed_store(name, 3);
    if compacted {
        compact_and_release(&r, &w, 2, false);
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
    (r, id, failed.file_id)
}

#[test]
fn an_unopenable_sealed_segment_with_compacted_files_opens_degraded_and_its_query_fails() {
    let (r, id, file_id) = unopenable_store("unopenable-compacted", true, 0);
    let w = Writer::open(&r.config).expect("the start takes the segment as a torn prefix");
    let health = w.health();
    assert!(
        matches!(&health, Health::Degraded { reasons }
            if reasons.contains(&Reason::SegmentUnreadable { file_id })
                && !reasons.iter().any(|r| matches!(r, Reason::DataLost(_)))),
        "{health:?}"
    );
    w.shutdown().unwrap();
    drop(w);
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let got = reader
        .facts(id, all, View::Current)
        .map_err(|e| e.to_string())
        .and_then(|it| {
            it.map(|f| f.map_err(|e| e.to_string()))
                .collect::<Result<Vec<_>, _>>()
        });
    assert!(
        got.as_ref().is_err_and(|e| e.contains("injected")),
        "{got:?}"
    );
}

#[test]
fn an_unopenable_sealed_segment_with_no_compacted_files_refuses_with_registry_missing() {
    let (r, _, _) = unopenable_store("unopenable-bare", false, 0);
    let got = Writer::open(&r.config).map(|_| ());
    assert!(
        matches!(got, Err(crate::error::OpenError::RegistryMissing { .. })),
        "{got:?}"
    );
}

#[test]
fn past_an_unopenable_middle_sealed_segment_the_start_opens_degraded_and_keeps_the_next_segments_facts()
 {
    let (r, id, file_id) = unopenable_store("unopenable-middle", true, 1);
    let w =
        Arc::new(Writer::open(&r.config).expect("the next segment follows the passed-over one"));
    assert!(
        matches!(&w.health(), Health::Degraded { reasons } if reasons.contains(&Reason::SegmentUnreadable { file_id })),
        "{:?}",
        w.health()
    );
    emit(&w, id, 20, "SEG-2");
    let stats = w.series_stats(id).unwrap_or_default();
    assert_eq!(stats.duplicates_dropped, 1, "{stats:?}");
}

/// Q-7646: with the newest sealed segment unopenable the start refuses with an I/O error instead of passing over it.
#[test]
#[ignore = "Q-7646"]
fn past_an_unopenable_newest_sealed_segment_the_start_opens_degraded() {
    let (r, _, file_id) = unopenable_store("unopenable-newest", true, 2);
    let w = Writer::open(&r.config).expect("the open segment follows the passed-over one");
    assert!(
        matches!(&w.health(), Health::Degraded { reasons } if reasons.contains(&Reason::SegmentUnreadable { file_id })),
        "{:?}",
        w.health()
    );
}

/// Q-7770: a series defined only in a passed-over segment above what the compacted files cover would be lost.
#[test]
fn a_start_past_a_segment_the_compacted_files_do_not_cover_refuses_with_registry_missing() {
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    crate::durable::manifest::listing::LISTS.set(false);
    let r = rig("uncovered-pass", true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    let spec_b = SeriesSpec::new("a/b/other", Kind::Text, "");
    for k in 0..3usize {
        if k == 1 {
            let b = w.define(&spec_b).unwrap();
            emit(&w, b, 5, "B-ONLY");
        }
        emit(&w, id, 10 * k as i64, &format!("SEG-{k}"));
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 10 * k as i64 + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
    compact_and_release(&r, &w, 1, false);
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
    let failed = sealed_names(&r)[1];
    r.fs.fail_opens(Some(&failed.to_string()));
    let got = Writer::open(&r.config).map(|_| ());
    assert!(
        matches!(&got, Err(crate::error::OpenError::RegistryMissing { file, .. })
            if file.ends_with(failed.to_string())),
        "{got:?}"
    );
}

#[test]
fn an_unopenable_open_segment_is_not_passed_over_and_the_start_refuses() {
    let (r, w, id) = sealed_store("unopenable-open", 3);
    compact_and_release(&r, &w, 2, false);
    emit(&w, id, 1_000, "ABOVE");
    w.shutdown().unwrap();
    drop(w);
    let open =
        r.fs.read_dir(&r.dir.join(LOG_DIR))
            .unwrap()
            .into_iter()
            .filter_map(|e| SegmentName::parse(&e.name).filter(|n| !n.sealed))
            .max_by_key(|n| n.file_id)
            .expect("an open segment");
    r.fs.fail_opens(Some(&open.to_string()));
    let got = Writer::open(&r.config).map(|_| ());
    assert!(
        matches!(got, Err(crate::error::OpenError::Io { .. })),
        "{got:?}"
    );
}

#[test]
fn an_unreadable_compacted_file_under_a_passed_over_segment_refuses() {
    let (r, w, id) = sealed_store("unopenable-unread-compacted", 3);
    let before: std::collections::BTreeSet<_> = r.fs.paths().into_iter().collect();
    compact_and_release(&r, &w, 2, false);
    let added: Vec<_> =
        r.fs.paths()
            .into_iter()
            .filter(|p| !before.contains(p))
            .filter(|p| {
                !p.starts_with(r.dir.join(LOG_DIR))
                    && !p.ends_with(kvik_log::store::MANIFEST)
                    && !p.starts_with(r.dir.join(kvik_log::registry::REGISTRY_DIR))
                    && !p.components().any(|c| c.as_os_str() == "derived")
            })
            .collect();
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
    let compacted = added.first().expect("a compacted file");
    let name = compacted.file_name().unwrap().to_str().unwrap().to_string();
    r.fs.fail_reads(Some(&name));
    r.fs.fail_opens(Some(&sealed_names(&r)[0].to_string()));
    let got = Writer::open(&r.config).map(|_| ());
    assert!(
        matches!(got, Err(crate::error::OpenError::Io { .. })),
        "{got:?}"
    );
}

/// Q-7771: a sealed segment that fails once is read again, not passed over; the second read of the file is the
/// origin read's.
#[test]
fn a_sealed_segment_readable_on_the_second_try_is_not_passed_over() {
    let (r, _, _) = unopenable_store("unopenable-once", true, 0);
    r.fs.fail_opens(None);
    let first = sealed_names(&r)[0].to_string();
    r.fs.fail_nth(
        kvik_log::fs::FaultOp::Read,
        &first,
        1,
        std::io::ErrorKind::Other,
    );
    let w = Writer::open(&r.config).expect("the second read succeeds");
    let health = w.health();
    assert!(
        !matches!(&health, Health::Degraded { reasons }
            if reasons.iter().any(|r| matches!(r, Reason::SegmentUnreadable { .. }))),
        "{health:?}"
    );
}

#[test]
fn a_torn_segment_whose_compacted_files_are_all_damaged_refuses_with_registry_missing() {
    let (r, _, _) = unopenable_store("torn-damaged", true, 0);
    for p in kvc_files(&r) {
        r.fs.poke(&p, 64, b"XXXXXXXX");
    }
    match Writer::open(&r.config) {
        Err(crate::error::OpenError::RegistryMissing { .. }) => {}
        Err(e) => panic!("refused otherwise: {e:?}"),
        Ok(w) => panic!("opened: health {:?}", w.health()),
    }
}
