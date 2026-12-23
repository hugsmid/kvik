//! A panic inside a step of the job (Q-4111).

use std::sync::atomic::{AtomicBool, Ordering};

use super::clock_jump::InAStep;
use super::*;

/// A listed store whose job is `job` and panics in its first step that opens a file.
fn panicking(name: &str, job: Job) -> (Rig, Arc<Writer>, Arc<AtomicBool>) {
    let r = listed_store(name);
    let panicked = Arc::new(AtomicBool::new(false));
    let fs = Arc::new(InAStep {
        fs: r.fs.clone(),
        done: panicked.clone(),
        act: Box::new(|| panic!("injected in a step")),
    });
    let w = r
        .try_open_on(fs, job, crate::config::Limits::default())
        .unwrap();
    (r, w, panicked)
}

#[test]
fn a_panic_in_a_step_a_settle_takes_fails_the_settle() {
    let (r, w, panicked) = panicking("job-panic-settle", Job::Slow);
    let e = w.settle_job().unwrap_err().to_string();
    assert!(e.contains("injected in a step"), "{e}");
    assert!(panicked.load(Ordering::SeqCst));
    let id = define(&w);
    emit(&w, id, 4);
    w.shutdown().unwrap();
    let w = r.open(Job::On);
    let id = w.store_id;
    r.until("compacted by the next process", || r.caught_up(&id));
    w.shutdown().unwrap();
    r.check(&id);
}

#[test]
fn a_panic_in_the_chunk_job_stops_the_job_and_leaves_the_store_writable() {
    let (r, w, panicked) = panicking("job-panic", Job::On);
    let stopped = |w: &Writer| {
        let Health::Degraded { reasons } = w.health() else {
            return false;
        };
        reasons.iter().any(|x| {
            matches!(x, Reason::CompactionBehind { cause, .. } if *cause == CompactionCause::Stopped)
        })
    };
    r.until("the job stopped", || {
        panicked.load(Ordering::SeqCst) && stopped(&w)
    });
    let id = define(&w);
    // Seals and listing are the maintenance thread's: it is still there.
    emit(&w, id, 4);
    let listed = r.listed(&w.store_id);
    for t in 5..=6 {
        r.seal(&w, id, t);
    }
    r.until("listed", || r.listed(&w.store_id) > listed);
    assert!(!r.caught_up(&w.store_id));
    let e = w.settle_job().unwrap_err().to_string();
    assert!(e.contains("injected in a step"), "{e}");
    assert!(stopped(&w), "a settle does not start it again");
    w.shutdown().unwrap();
    let w = r.open(Job::On);
    let id = w.store_id;
    r.until("compacted by the next process", || r.caught_up(&id));
    w.shutdown().unwrap();
    r.check(&id);
}
