//! Backup and restore (spec §8; `docs/api.md` Backup and restore).
//! [`Store::attach_backup`](crate::Store::attach_backup) backs a store up and
//! [`Store::restore`](crate::Store::restore) restores one, `Full` or `Drill`.
//! The sink trait and its types live in `kvik-sink-api` and are re-exported
//! here unchanged; an S3-compatible implementation and an in-memory fake are
//! in the `kvik-sink` crate.

#[cfg(feature = "unstable")]
use std::ops::Range;

use crate::time::Timestamp;
use crate::types::Position;

pub use kvik_sink_api::{
    BackupSink, ListPage, SinkError, SinkFuture, Stored, Verified, VerifyError,
};

/// How files are encrypted before upload (spec §8 Encryption).
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Encryption {
    /// A 256-bit key supplied by the application.
    Key([u8; 32]),
}

impl std::fmt::Debug for Encryption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Encryption::Key(..)")
    }
}

/// What a restore does (spec §8 Restore).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RestoreMode {
    /// Claim the next generation and restore every file, then accept ingest.
    #[default]
    Full,
    /// A drill: restore read-only, claim and upload nothing.
    Drill,
    /// Restore part of the store (roadmap 8.3f; `NotSupportedYet` until then).
    #[cfg(feature = "unstable")]
    Partial(RestoreScope),
}

/// The part of a store a partial restore brings back (roadmap 8.3f).
#[cfg(feature = "unstable")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RestoreScope {
    /// The commit-time range; `None`: all of it.
    pub time: Option<Range<Timestamp>>,
}

/// How [`Store::restore`](crate::Store::restore) runs (spec §8 Restore); a [`RestoreMode`] alone converts to one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RestoreOptions {
    /// What the restore does.
    pub mode: RestoreMode,
    /// The store to restore from a bucket that holds several; `None`: the only one there.
    pub store_id: Option<[u8; 16]>,
}

impl RestoreOptions {
    /// `mode`, of the only store in the bucket.
    pub fn new(mode: RestoreMode) -> Self {
        Self {
            mode,
            store_id: None,
        }
    }

    /// Sets `store_id`.
    pub fn store_id(mut self, store_id: [u8; 16]) -> Self {
        self.store_id = Some(store_id);
        self
    }
}

impl From<RestoreMode> for RestoreOptions {
    fn from(mode: RestoreMode) -> Self {
        Self::new(mode)
    }
}

/// What a restore restored (spec §8 Restore, Generations). A bucket put back to an earlier state restores that state
/// and nothing in the bucket tells, so compare `last_commit` with the time expected.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RestoreReport {
    /// The store restored.
    pub store_id: [u8; 16],
    /// It was a drill.
    pub drill: bool,
    /// The generation the restored store runs in.
    pub generation: u32,
    /// The generation of the records read.
    pub source_generation: u32,
    /// The last position restored.
    pub restored_end: Position,
    /// The commit time of the last fact restored; `None` when none of the log segments restored is in the
    /// directory, or the last of them cannot be read (Q-13171).
    pub last_commit: Option<Timestamp>,
    /// Generations taken between the two that hold no records: the restores that claimed them never finished their
    /// first upload, their records are gone from the bucket, or the object under the claim's key is no claim.
    pub claims_passed_over: u32,
    /// An earlier last-uploaded marker was checked in place of the latest (Q-614).
    pub marker_fallback: Option<MarkerFallback>,
    /// Files of the generation read that are in the bucket and that no record names, which the restore left out
    /// (Q-613).
    pub unnamed_files: u64,
    /// The ranges the bucket no longer holds, in log order: facts of the source that are not in the restored store
    /// (Q-13549). Losses the source had recorded itself are not among them, nor those the restored store records later.
    pub lost: Vec<RestoreLoss>,
}

/// A log segment a restore could not fetch and recorded lost (spec §8 Restore, Failures and end).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RestoreLoss {
    /// The segment.
    pub file_id: u64,
    /// Its first position.
    pub first: Position,
    /// Its last position.
    pub last: Position,
}

/// The latest last-uploaded marker of a bucket did not open and an earlier one was checked (Q-614).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct MarkerFallback {
    /// The generation read.
    pub generation: u32,
    /// The sequence of the marker checked.
    pub used: u64,
    /// The later markers passed over.
    pub passed_over: u64,
}

/// What [`Store::rebuild`](crate::Store::rebuild) recomputes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rebuild {
    /// Every derived structure, from the facts.
    #[default]
    Derived,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    #[test]
    fn the_reexported_sink_items_are_the_leaf_crates() {
        let _: fn(kvik_sink_api::Stored) -> crate::Stored = |s| s;
        let _: fn(kvik_sink_api::ListPage) -> crate::ListPage = |p| p;
        let _: fn(kvik_sink_api::SinkError) -> crate::SinkError = |e| e;
        let _: fn(kvik_sink_api::Verified) -> crate::Verified = |v| v;
        let _: fn(kvik_sink_api::VerifyError) -> crate::VerifyError = |e| e;
        let _: fn(kvik_sink_api::SinkFuture<'static, ()>) -> crate::SinkFuture<'static, ()> = |f| f;
        let _: fn(Arc<dyn kvik_sink_api::BackupSink>) -> Arc<dyn crate::BackupSink> = |s| s;
    }
}
