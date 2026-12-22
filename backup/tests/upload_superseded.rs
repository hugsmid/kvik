//! A writer that finds a higher generation claimed stops uploading for good (`spec.md` §8 Generations; Q-265), and
//! one that finds another object under a claim's key stops while it is there (Q-13036).

#[allow(dead_code)]
#[path = "support/claim.rs"]
mod claims;
mod upload_support;

use std::time::Duration;

use claims::sealed_claim;
use kvik_backup::fake::block_on;
use kvik_backup::keys::Keys;
use kvik_backup::upload::{BackupDriver, Refused, Step, UploadError};
use upload_support::*;

fn record_puts(h: &Harness) -> usize {
    let prefix = Keys::new(ID).records_prefix(0);
    h.events()
        .iter()
        .filter(|e| matches!(e, Event::Put(k) if k.starts_with(&prefix)))
        .count()
}

fn claim(h: &Harness, generation: u32) {
    let claim = sealed_claim(ID, KEY, generation, 5);
    h.sink.mem.set(&Keys::new(ID).claim(generation), &claim);
}

fn three() -> Harness {
    let mut h = Harness::new();
    for len in [10, 70_000, 3] {
        h.seal(len);
    }
    h
}

#[test]
fn a_claim_above_the_stores_generation_stops_uploads_at_the_first_record() {
    let h = three();
    claim(&h, 1);
    let mut d = h.driver();
    let s = run_to_fault(&mut d, Duration::ZERO);
    assert!(
        matches!(s, Step::Failed(UploadError::Superseded { by: 1 })),
        "{s:?}"
    );
    let puts: Vec<Event> = h
        .events()
        .into_iter()
        .filter(|e| matches!(e, Event::Put(_)))
        .collect();
    assert_eq!(puts, vec![Event::Put(Keys::new(ID).store())]);
    let before = h.events().len();
    // A claim is never withdrawn; a bucket that stops reporting it does not restart uploads.
    h.sink.mem.remove(&Keys::new(ID).claim(1));
    for _ in 0..3 {
        let s = block_on(d.step(Duration::ZERO));
        assert!(matches!(s, Step::Failed(UploadError::Superseded { by: 1 })));
    }
    assert_eq!(h.events().len(), before, "nothing more after it stops");
}

#[test]
fn a_claim_made_while_uploading_stops_the_next_record_and_names_the_highest() {
    let h = three();
    let mut d = h.driver();
    for _ in 0..10_000 {
        assert!(matches!(block_on(d.step(Duration::ZERO)), Step::Progress));
        if record_puts(&h) > 0 {
            break;
        }
    }
    let uploaded = record_puts(&h);
    assert!(uploaded > 0);
    claim(&h, 1);
    claim(&h, 2);
    let s = run_to_fault(&mut d, Duration::ZERO);
    assert!(
        matches!(s, Step::Failed(UploadError::Superseded { by: 2 })),
        "{s:?}"
    );
    assert_eq!(record_puts(&h), uploaded);
    assert!(d.progress().last_error.is_some());
}

fn foreign(s: &Step, g: u32) -> bool {
    let at = Keys::new(ID).claim(g);
    matches!(s, Step::Failed(UploadError::ForeignClaim { generation, key }) if *generation == g && *key == at)
}

#[test]
fn an_object_that_is_no_claim_stops_uploads_while_it_is_there_and_names_its_key() {
    let h = three();
    let at = Keys::new(ID).claim(1);
    h.sink.mem.set(&at, b"claim");
    let mut d = h.driver();
    let s = run_to_fault(&mut d, Duration::ZERO);
    assert!(foreign(&s, 1), "{s:?}");
    let s = block_on(d.step(Duration::ZERO));
    assert!(foreign(&s, 1), "{s:?}");
    assert_eq!(record_puts(&h), 0);
    let progress = d.progress();
    assert!(progress.last_error.unwrap().starts_with(&at));
    assert!(progress.failing_since.is_some());
    h.sink.mem.remove(&at);
    let mut now = Duration::ZERO;
    let s = run(&mut d, &mut now, 1_000);
    assert!(matches!(s, Step::Idle), "{s:?}");
    assert!(record_puts(&h) > 0);
    assert!(d.progress().failing_since.is_none());
}

#[test]
fn a_claim_beside_an_object_that_is_none_stops_uploads_for_good() {
    let h = three();
    h.sink.mem.set(&Keys::new(ID).claim(1), b"claim");
    claim(&h, 2);
    let s = run_to_fault(&mut h.driver(), Duration::ZERO);
    assert!(
        matches!(s, Step::Failed(UploadError::Superseded { by: 2 })),
        "{s:?}"
    );
}

/// Q-13173: refused, not attached and stalled; the probe passes once the object is gone.
#[test]
fn the_probe_refuses_a_bucket_with_an_object_that_is_no_claim_above_the_store_generation() {
    let h = three();
    let at = Keys::new(ID).claim(1);
    h.sink.mem.set(&at, b"claim");
    let mut n = 0;
    let mut nonce = || {
        n += 1;
        n
    };
    let mut d = h.driver();
    let r = block_on(d.probe(&mut nonce));
    assert_eq!(r, Err(Refused::ForeignClaim { generation: 1 }));
    h.sink.mem.remove(&at);
    assert_eq!(block_on(d.probe(&mut nonce)), Ok(()));
}
