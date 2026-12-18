//! Q-11661: a reader's whole-log reads over a removed sealed segment the compacted files cover.

use super::*;

/// A store of three sealed segments, the lowest two compacted but not released; the second is then removed with no
/// record.
fn removed_covered(name: &str) -> Rig {
    let (r, w, _) = sealed_store(name, 3);
    compact_and_release(&r, &w, 2, false);
    w.shutdown().unwrap();
    drop(w);
    let gone = sealed_names(&r)[1];
    r.fs.remove_file(&r.dir.join(LOG_DIR).join(gone.to_string()))
        .unwrap();
    r
}

#[test]
fn the_fact_index_passes_over_a_removed_segment_the_compacted_files_cover() {
    let r = removed_covered("removed-covered-index");
    let hour = Duration::from_secs(3_600);
    let reader =
        crate::durable::reader::DurableReader::open(&r.dir, &r.config.env, hour, hour).unwrap();
    reader.find_losses().unwrap();
    reader.find_losses().unwrap();
}
