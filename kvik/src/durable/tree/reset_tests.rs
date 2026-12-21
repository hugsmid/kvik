//! Q-12457: a clean start after a torn-tail kill keeps the tree, whose roots are at or below the reset, and serves
//! per-series reads from it.

use std::sync::Arc;

use kvik_log::fs::Fs;

use super::read::TreeAt;
use super::rebuild_tests::{covers_everything, newest_root};
use super::tests::Store;
use crate::types::{Intent, Reading, Value};

/// Per-series entries the newest root serves at level 2, or `None` when it does not cover the series.
fn served(st: &Store) -> Option<usize> {
    let root = newest_root(&st.fs, &st.dir);
    if !covers_everything(&root) {
        return None;
    }
    let fs: Arc<dyn Fs> = Arc::new(st.fs.clone());
    let tree = TreeAt::of_root(root, fs, &st.dir, 1 << 20);
    let w = tree.window(i64::MIN, i64::MAX);
    let mut n = 0;
    tree.each_visible(&w, st.id.0, 2, (i64::MIN, i64::MAX), |_| {
        n += 1;
        true
    })
    .ok()?;
    Some(n)
}

#[test]
fn a_clean_start_after_a_torn_kill_serves_per_series_reads_from_the_tree() {
    let mut torn = 0;
    for torn_after in [1usize, 4, 8, 13, 21] {
        let mut st = Store::new_hand(&format!("torn-{torn_after}"));
        let readings: Vec<(u64, Option<f64>)> =
            (0..2_000).map(|k| (k * 60, Some(k as f64))).collect();
        st.emit(Intent::Normal, &readings);
        st.stop();
        st.reopen();
        let settled = newest_root(&st.fs, &st.dir);
        let entries = served(&st).expect("a settled tree serves the series");
        assert!(entries > 0);
        st.fs.crash_after(torn_after);
        let now = st.clock.wall().0;
        for j in 0..40 {
            let r = Reading::new(st.id, crate::time::Timestamp(now + j), Value::F64(2.0));
            let _ = st.w.emit(&[r], Intent::Normal, true);
        }
        let copy = st.fs.snapshot();
        let _ = st.w.shutdown();
        copy.restart();
        st.fs = copy;
        st.reopen();
        st.stop();
        st.reopen();
        let after = newest_root(&st.fs, &st.dir);
        if after.reset == settled.reset {
            continue;
        }
        torn += 1;
        let got = served(&st);
        assert!(
            got.is_some_and(|n| n >= entries),
            "torn after {torn_after}: the clean start after the recovery serves {got:?}, the settled tree {entries}"
        );
        assert!(
            settled.parts.iter().all(|p| after.parts.contains(p)),
            "torn after {torn_after}: the settled parts are kept"
        );
    }
    assert!(torn > 0, "no kill tore the tail");
}
