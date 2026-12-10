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
