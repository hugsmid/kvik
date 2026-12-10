//! Q-7525, Q-7645: an unseeded start over a sealed segment that cannot be opened takes it as a torn prefix.

use super::*;
use crate::config::ReaderConfig;
use crate::health::{Health, Reason};
use crate::read::View;
use crate::store::Reader;
use crate::time::TimeRange;

/// A store of three sealed segments, the lowest two compacted but not released, with no series directory or
/// registry file, and opens of the lowest segment failing; returns that segment's file id.
fn unopenable_store(name: &str, compacted: bool) -> (Rig, SeriesId, u64) {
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
    let first = sealed_names(&r)[0];
    r.fs.fail_opens(Some(&first.to_string()));
    (r, id, first.file_id)
}

#[test]
fn an_unopenable_sealed_segment_with_compacted_files_opens_degraded_and_its_query_fails() {
    let (r, id, file_id) = unopenable_store("unopenable-compacted", true);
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
    let (r, _, _) = unopenable_store("unopenable-bare", false);
    let got = Writer::open(&r.config).map(|_| ());
    assert!(
        matches!(got, Err(crate::error::OpenError::RegistryMissing { .. })),
        "{got:?}"
    );
}
