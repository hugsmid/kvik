//! `StdFs::read_dir` against entries created and removed during the listing (RC-16).
#![cfg(unix)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use kvik_log::fs::{Fs, OpenMode, StdFs};

#[test]
fn a_listing_racing_unlinks_returns_the_entries_present_throughout() {
    let dir = std::env::temp_dir().join(format!("kvik-log-listing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    StdFs.create_dir_all(&dir).unwrap();
    for i in 0..50 {
        StdFs
            .open(&dir.join(format!("stable-{i:02}")), OpenMode::CreateNew)
            .unwrap();
    }
    let stop = Arc::new(AtomicBool::new(false));
    let churn = {
        let (dir, stop) = (dir.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut i = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let p = dir.join(format!("t-{}", i % 8));
                let _ = std::fs::write(&p, b"x");
                let _ = std::fs::remove_file(&p);
                i += 1;
            }
        })
    };
    let mut bad = Vec::new();
    for round in 0..2_000 {
        match StdFs.read_dir(&dir) {
            Err(e) => bad.push(format!("round {round}: {e}")),
            Ok(v) if v.iter().filter(|e| e.name.starts_with("stable-")).count() != 50 => {
                bad.push(format!("round {round}: stable names missing"));
            }
            Ok(_) => {}
        }
    }
    stop.store(true, Ordering::Relaxed);
    churn.join().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(
        bad.is_empty(),
        "{} bad listings, first: {:?}",
        bad.len(),
        bad.first()
    );
}
