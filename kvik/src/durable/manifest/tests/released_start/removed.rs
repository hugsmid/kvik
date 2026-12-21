//! Q-11661: a reader's whole-log reads over a removed sealed segment the compacted files cover.

use super::*;

/// A store of three sealed segments, the lowest `compacted` of them compacted but not released; the second is then
/// removed with no record.
fn removed(name: &str, compacted: usize) -> Rig {
    let (r, w, _) = sealed_store(name, 3);
    compact_and_release(&r, &w, compacted, false);
    w.shutdown().unwrap();
    drop(w);
    let gone = sealed_names(&r)[1];
    r.fs.remove_file(&r.dir.join(LOG_DIR).join(gone.to_string()))
        .unwrap();
    r
}

#[test]
fn the_fact_index_passes_over_a_removed_segment_the_compacted_files_cover() {
    let r = removed("removed-covered-index", 2);
    let hour = Duration::from_secs(3_600);
    let reader =
        crate::durable::reader::DurableReader::open(&r.dir, &r.config.env, hour, hour).unwrap();
    reader.find_losses().unwrap();
    reader.find_losses().unwrap();
}

#[test]
fn the_fact_index_fails_over_a_removed_segment_the_compacted_files_do_not_cover() {
    let r = removed("removed-uncovered-index", 1);
    let hour = Duration::from_secs(3_600);
    let reader =
        crate::durable::reader::DurableReader::open(&r.dir, &r.config.env, hour, hour).unwrap();
    let got = reader.find_losses();
    assert!(
        matches!(&got, Err(crate::error::QueryError::NotAvailable { reason }) if reason.contains("is missing")),
        "{got:?}"
    );
}

/// Q-11660, Q-7770: the start passes over a missing segment only where the compacted files cover it.
#[test]
fn an_unseeded_start_over_a_removed_segment_the_compacted_files_do_not_cover_refuses() {
    let r = removed("removed-uncovered-start", 1);
    for p in r.fs.paths() {
        if p.starts_with(r.dir.join(kvik_log::registry::REGISTRY_DIR))
            || p.components().any(|c| c.as_os_str() == "derived")
        {
            r.fs.remove_file(&p).unwrap();
        }
    }
    let got = Writer::open(&r.config).map(|_| ());
    assert!(
        matches!(got, Err(crate::error::OpenError::RegistryMissing { .. })),
        "{got:?}"
    );
}
