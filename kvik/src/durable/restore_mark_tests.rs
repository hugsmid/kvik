//! A restored store's lost `log/MARK` (Q-9180): once its generation has segments it recovers as a plain store does.

use super::*;

fn use_once(r: &Rig, name: &str) {
    let s = r.open(DST).unwrap();
    let id = block_on(s.define_series(gauge(&format!("site/{name}/x")))).unwrap();
    for i in 0..6 {
        emit(&s, id, 200 + i, i as f64);
    }
    r.seal(&s, DST);
    crate::settle_retry::settle_retrying(|| s.settle());
    shut(s);
}

fn counts(s: &Store) -> Vec<usize> {
    (1..=4u32).map(|k| history(s, SeriesId(k)).len()).collect()
}

fn remove_mark(r: &Rig) {
    r.fs.remove_file(
        &Path::new(DST)
            .join(kvik_log::store::LOG_DIR)
            .join(kvik_log::store::MARK),
    )
    .unwrap();
}

#[test]
fn a_used_restored_store_whose_mark_is_lost_opens_with_a_possible_loss() {
    let r = Rig::new();
    source(&r, 12, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    r.restore(DST, sink).unwrap();
    use_once(&r, "c");
    use_once(&r, "d");
    let s = r.open(DST).unwrap();
    let before = counts(&s);
    shut(s);
    remove_mark(&r);

    let s = r.open(DST).unwrap();
    assert_eq!(counts(&s), before);
    assert!(
        s.losses()
            .iter()
            .any(|l| l.kind == crate::health::LossKind::PossibleLoss),
        "{:?}",
        s.losses()
    );
    assert!(
        s.reader()
            .losses()
            .iter()
            .any(|l| l.kind == crate::health::LossKind::PossibleLoss)
    );
    shut(s);
}
