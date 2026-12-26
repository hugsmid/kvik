//! Waiting for a durable store's release check.

use std::path::Path;
use std::time::{Duration, Instant};

use kvik::Store;
use kvik::env::MemFs;
use kvik_log::name::SegmentName;

/// Longer than the minute after which the job tries a held release again.
pub const RELEASE_LIMIT: Duration = Duration::from_secs(120);

/// The sealed segments in the log directory of the store in `dir`.
pub fn sealed_names(fs: &MemFs, dir: &str) -> Vec<SegmentName> {
    let log = Path::new(dir).join("log");
    fs.paths()
        .into_iter()
        .filter(|p| p.starts_with(&log))
        .filter_map(|p| SegmentName::parse(p.file_name()?.to_str()?))
        .filter(|n| n.sealed)
        .collect()
}

/// Waits until only the highest sealed segment is left or a release check of this start has held the lowest one,
/// and gives the reason. The job then waits a minute of real time.
pub fn await_release(fs: &MemFs, dir: &str, s: &Store) -> Option<String> {
    let deadline = Instant::now() + RELEASE_LIMIT;
    while sealed_names(fs, dir).len() > 1 {
        let m = s.stats().maintenance;
        // A read-back is the job's own next step, and its reason stands until a later check.
        if let Some(why) = &m.awaiting_release
            && !why.starts_with("NoDeviceReadBack")
        {
            return m.awaiting_release;
        }
        assert!(
            Instant::now() < deadline,
            "no release check decided: {:?}: {m:?}",
            sealed_names(fs, dir)
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    None
}
