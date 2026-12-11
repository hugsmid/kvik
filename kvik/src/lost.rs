//! Recording a damaged compacted file as lost (corruption-ack design section 2).

use crate::error::WriteError;

/// A compacted file, as `Reason::CompactedFileDamaged` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CompactedFile {
    /// Its generation.
    pub generation: u32,
    /// Its file id.
    pub file_id: u64,
}

/// The arguments of `Store::record_file_lost`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordLost {
    /// The file to record lost.
    pub file: CompactedFile,
    /// Takes a read-back that fails with an IO error as damage (Q-7022).
    pub accept_unreadable: bool,
}

/// Why `Store::record_file_lost` failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RecordLostError {
    /// The store could not take the write.
    #[error(transparent)]
    Write(#[from] WriteError),
    /// The store refused the call, and wrote nothing as lost.
    #[error(transparent)]
    Refused(#[from] LostRefusal),
}

/// Why a file cannot be recorded lost, in the order checked.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LostRefusal {
    /// No live compacted file of that generation and id, and no loss recorded for it.
    #[error("no live compacted file of that generation and id")]
    NotCompacted,
    /// The file has no range, or its range spans generations.
    #[error("the file's range is missing or spans generations")]
    RangeUnsupported,
    /// The chunk job may still repair the file, or its task or held publish names it.
    #[error("the chunk job may still act on the file")]
    JobHolds,
    /// The device read-back matched; `cleared` says a quarantine was lifted.
    #[error("the file reads back clean (quarantine cleared: {cleared})")]
    ReadsClean {
        /// Whether a quarantine record was cleared.
        cleared: bool,
    },
    /// The read-back failed with an IO error and `accept_unreadable` was not given.
    #[error("the file could not be read back: {error}")]
    Unreadable {
        /// The IO error.
        error: String,
    },
    /// The data or log directory could not be synced or listed.
    #[error("the directories could not be synced or listed: {error}")]
    ListingFailed {
        /// The IO error.
        error: String,
    },
    /// A segment in the local log overlaps the file's range.
    #[error("log segment {file_id} still holds the range")]
    LogHolds {
        /// The segment.
        file_id: u64,
    },
    /// A live, undamaged compacted file outside the file's run overlaps it.
    #[error("compacted file {file_id} still holds the range")]
    FileHolds {
        /// The file.
        file_id: u64,
    },
    /// A retired input under the file is on disk, so a repair can bring it back.
    #[error("retired input {file_id} is still on disk")]
    InputsHeld {
        /// The input.
        file_id: u64,
    },
    /// The store has a backup attached.
    #[error("the store has a backup")]
    Backup,
    /// A rebuild is provisional or the catalogue is held.
    #[error("the manifest is held")]
    ManifestHeld,
}
