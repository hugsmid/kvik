//! Q-12457: a clean start after a torn-tail kill keeps the tree, whose roots are at or below the reset, and serves
//! per-series reads from it.

use std::sync::Arc;

use kvik_log::fs::Fs;

use super::read::TreeAt;
use super::rebuild_tests::{covers_everything, newest_root};
use super::tests::{Store, wait};
use crate::durable::torn_tail_tests::{KILLS, killed_in_log_write};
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
    for (whole, fifths) in KILLS {
        let at = format!("torn at {fifths}/5 of a batch after {whole}");
        let mut st = Store::new_hand(&format!("torn-{whole}"));
        let readings: Vec<(u64, Option<f64>)> =
            (0..2_000).map(|k| (k * 60, Some(k as f64))).collect();
        st.emit(Intent::Normal, &readings);
        st.stop();
        st.reopen();
        let settled = newest_root(&st.fs, &st.dir);
        let entries = served(&st).expect("a settled tree serves the series");
        assert!(entries > 0);
        let now = st.clock.wall().0;
        let emit = |j: usize| {
            let t = crate::time::Timestamp(now + j as i64);
            let r = Reading::new(st.id, t, Value::F64(2.0));
            wait(st.w.emit(&[r], Intent::Normal, true).unwrap());
        };
        (0..whole).for_each(emit);
        let copy = killed_in_log_write(&st.fs, &st.dir, fifths, || emit(whole));
        let _ = st.w.shutdown();
        st.fs = copy;
        st.reopen();
        st.stop();
        st.reopen();
        let after = newest_root(&st.fs, &st.dir);
        assert_ne!(after.reset, settled.reset, "{at}: the kill tore the tail");
        let got = served(&st);
        assert!(
            got.is_some_and(|n| n >= entries),
            "{at}: the clean start after the recovery serves {got:?}, the settled tree {entries}"
        );
        assert!(
            settled.parts.iter().all(|p| after.parts.contains(p)),
            "{at}: the settled parts are kept"
        );
    }
}
