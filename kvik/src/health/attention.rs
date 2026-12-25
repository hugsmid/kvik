//! What asks for a person (`spec.md` §8 Attention).

use crate::error::Fault;
use crate::time::{Span, Timestamp};
use crate::types::Position;

/// Something a person should look at (`spec.md` §8 Attention). A corruption alone never degrades
/// [`Health`](super::Health).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Alert {
    /// A corruption no manifest record names as seen.
    Corruption(CorruptionReport),
    /// At least `repair.suspect_after` corruptions, seen or not, within `repair.suspect_within` of now.
    StorageSuspect {
        /// How many.
        corruptions: u32,
        /// The window.
        within: Span,
    },
    /// The store's fault, while it holds.
    Fault(Fault),
    /// The backup is stalled or its bucket refused.
    BackupFailed {
        /// When the stall began, or of the first refusal since the last attach that passed.
        since: Timestamp,
    },
}

/// One corruption, as `acknowledge_corruptions` names it (`format.md` A.14).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum CorruptionId {
    /// A finding of a file, by its quarantine record.
    File {
        /// The file kind.
        kind: u8,
        /// The file id.
        file_id: u64,
        /// The quarantine record's epoch.
        epoch: Option<u64>,
    },
    /// A lost range, by its loss's identity.
    Range(Position),
    /// A corrupt manifest record.
    ManifestRecord {
        /// Its epoch.
        epoch: u64,
    },
}

/// A corruption and what became of it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CorruptionReport {
    /// The corruption.
    pub id: CorruptionId,
    /// When the record naming it was written.
    pub found_at: Timestamp,
    /// The loss it caused, if one is recorded.
    pub loss: Option<Position>,
    /// Whether its file was replaced or read back clean.
    pub repaired: bool,
    /// The damaged file kept beside its replacement from a copy until the corruption is seen, relative to the store
    /// directory, e.g. `data/<N>.damaged-<e>` (restore-83 2.4, Q-11113).
    pub kept: Option<std::path::PathBuf>,
}
