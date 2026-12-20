//! A store dropped while the tree job holds the store's reader call (`docs/api.md` Handles and life cycle).

use std::sync::mpsc;
use std::time::Duration;

use super::tests::{Store, skew};
use crate::config::{StoreConfig, TreeConfig};
use crate::durable::Writer;
use crate::durable::pause::{Gate, Point};
use crate::env::Env;
use crate::error::OpenError;
use crate::types::Intent;

#[test]
fn a_store_dropped_while_the_tree_job_opens_its_reader_is_not_locked_once_the_drop_returns() {
    let mut st = Store::new("dropped-at-reader");
    st.emit(Intent::Normal, &[(10, Some(1.0))]);
    let gate = Gate::new(&st.dir, Point::TreeReaders);
    let step = Duration::from_secs(16 * 60);
    st.clock.advance(step);
    skew().fetch_add(
        u64::try_from(step.as_nanos()).unwrap(),
        std::sync::atomic::Ordering::SeqCst,
    );
    gate.reached();
    let Store {
        fs, clock, dir, w, ..
    } = st;
    let (tx, rx) = mpsc::channel();
    let dropper = std::thread::spawn(move || {
        drop(w);
        let mut env = Env::test(clock);
        env.fs = std::sync::Arc::new(fs);
        env.background_timers = false;
        let config = StoreConfig::new(&dir, "Etc/UTC")
            .tree(TreeConfig::default().enabled(true))
            .env(env);
        let again = Writer::open(&config);
        let locked = matches!(again, Err(OpenError::Locked));
        let _ = tx.send(locked);
        if let Ok(w) = again {
            w.shutdown().unwrap();
        }
    });
    // A drop that waits for `kvik-maint` waits here until the gate opens; one that does not reopens at once.
    let early = rx.recv_timeout(Duration::from_millis(500)).ok();
    gate.release();
    let locked = early.unwrap_or_else(|| rx.recv().unwrap());
    dropper.join().unwrap();
    assert!(
        !locked,
        "the reopen after the drop met the store still locked"
    );
}

#[test]
fn a_reader_the_tree_job_opens_after_shutdown_began_has_no_fan_out_watch() {
    let mut st = Store::new("closed-at-reader");
    // Armed before any pass can fill the reader slot: the slot hands back a reader opened earlier, watch and all.
    let gate = Gate::new(&st.dir, Point::TreeReaders);
    st.emit(Intent::Normal, &[(10, Some(1.0))]);
    let step = Duration::from_secs(16 * 60);
    st.clock.advance(step);
    skew().fetch_add(
        u64::try_from(step.as_nanos()).unwrap(),
        std::sync::atomic::Ordering::SeqCst,
    );
    gate.reached();
    let w = st.w.clone();
    assert!(crate::durable::lock(&w.reader).is_none());
    let stopper = std::thread::spawn({
        let w = w.clone();
        move || w.shutdown().unwrap()
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !w.closed.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline, "shutdown not begun");
        std::thread::yield_now();
    }
    gate.release();
    stopper.join().unwrap();
    let opened = crate::durable::lock(&w.reader).clone();
    let opened = opened.expect("the call opened no reader");
    assert!(opened.writer().is_none());
}
