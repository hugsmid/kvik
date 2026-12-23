//! What one upload costs over a long backlog (Q-12793): the catalogue entries a step looks at do not grow with the
//! store.

mod upload_support;

use std::time::Duration;

use kvik_backup::fake::block_on;
use kvik_backup::upload::{BackupDriver, Step};
use kvik_files::record::Body;
use upload_support::*;

fn step(d: &mut Driver) -> u64 {
    let before = d.visited();
    let s = block_on(d.step(Duration::ZERO));
    assert!(matches!(s, Step::Progress), "{s:?}");
    d.visited() - before
}

/// The entries each of 40 steps looks at, from the tenth on, over `n` sealed segments.
fn visits(n: usize) -> Vec<u64> {
    let mut h = Harness::new();
    for _ in 0..n {
        h.seal(1);
    }
    let mut d = h.driver();
    for _ in 0..10 {
        step(&mut d);
    }
    let files = d.progress().uploaded_files;
    let v = (0..40).map(|_| step(&mut d)).collect();
    // Whole uploads: files, their copy-verified records, the records that wait for them and the markers.
    assert!(d.progress().uploaded_files >= files + 3);
    v
}

#[test]
fn one_upload_visits_as_many_catalogue_entries_at_1_000_and_10_000_segments() {
    let few = visits(1_000);
    assert!(
        few.iter().all(|n| *n <= 20) && few.iter().sum::<u64>() > 0,
        "{few:?}"
    );
    assert_eq!(few, visits(10_000));
}

#[test]
fn a_front_record_of_1_024_segments_is_not_rescanned_at_each_step() {
    let mut h = Harness::new();
    let d = (0..1_024).map(|_| h.write_segment(1)).collect();
    lock(&h.app()).append(Body::Sealed(d), T0).unwrap();
    let mut d = h.driver();
    for _ in 0..10 {
        step(&mut d);
    }
    assert!(d.progress().queued_records > 0);
    for _ in 0..100 {
        let n = step(&mut d);
        assert!(n <= 20, "{n} entries");
    }
    assert!(d.progress().queued_files > 800);
}
