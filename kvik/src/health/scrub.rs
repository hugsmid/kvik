//! The scheduled check's statistics (`spec.md` §8 Hashes).

use std::time::Duration;

use crate::time::Timestamp;

/// The scheduled check of local files in this process (durable backend; default with the check off).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScrubStats {
    /// When the current pass began, by the wall clock; `None` before the first.
    pub pass_started: Option<Timestamp>,
    /// When the last complete pass ended.
    pub last_pass_completed: Option<Timestamp>,
    /// Files read whole whose hash matched.
    pub files_checked: u64,
    /// Their bytes.
    pub bytes_checked: u64,
    /// Files whose hash differed on two reads that the check was first to mark (Q-11220).
    pub findings: u64,
    /// Files whose last read failed with an I/O error, tried again with doubling waits; never marked.
    pub unreadable: u64,
    /// Sealed local segments that no manifest record lists, which no pass reads (listing needs compaction on).
    pub unlisted: u64,
    /// Segments a failed read or the check named that a device read then found whole, so nothing was recorded
    /// (repair design A1.3 row 1, Q-10420).
    pub transient: u64,
    /// Of `files_checked`, those read while the platform could not drop the file's cached pages.
    pub unverified: u64,
    /// How far the next file's due time is behind now; zero when on schedule.
    pub behind: Duration,
    /// Why the check is idle, when its state file cannot be written.
    pub error: Option<String>,
}
