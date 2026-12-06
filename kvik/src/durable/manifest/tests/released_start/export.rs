//! Reads from the beginning across a release (chunk track design §6.2 C3e2).

use super::*;
use crate::config::ReaderConfig;
use crate::read::View;
use crate::store::Reader;
use crate::time::TimeRange;

fn everything(r: &Rig, id: SeriesId, view: View) -> Vec<String> {
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    reader
        .facts(id, all, view)
        .unwrap()
        .map(|f| format!("{:?}", f.unwrap()))
        .collect()
}

#[test]
fn an_export_from_the_beginning_reads_the_same_facts_after_a_release_as_before() {
    let (r, w, id) = sealed_store("export-across", 3);
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, id, 1_000, "ABOVE");
    w.shutdown().unwrap();
    drop(w);
    let before: Vec<_> = [View::History, View::Current]
        .map(|v| everything(&r, id, v))
        .into();
    assert_eq!(before[0].len(), 7, "every fact emitted");
    unlink(&r, &gone);
    let after: Vec<_> = [View::History, View::Current]
        .map(|v| everything(&r, id, v))
        .into();
    assert_eq!(after, before);
}
