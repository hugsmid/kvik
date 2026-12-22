//! Why the manifest takes no compaction in a process (`spec.md` §7 Manifest; Q-13035).

use std::fmt;

/// Why the store's manifest is held for the life of the process.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ManifestHold {
    /// A record is corrupt and the start did not rebuild it: the manifest takes no records.
    Corrupt,
    /// Its records are valid and contradict each other: the manifest takes no records.
    Contradicts {
        /// How.
        detail: String,
    },
    /// The start could not clean up the compacted files' directory: nothing is compacted.
    CleanUp {
        /// The failure.
        error: String,
    },
}

impl fmt::Display for ManifestHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ManifestHold::Corrupt => f.write_str("a record is corrupt"),
            ManifestHold::Contradicts { detail } => {
                write!(f, "its records contradict each other: {detail}")
            }
            ManifestHold::CleanUp { error } => write!(f, "the start's clean-up failed: {error}"),
        }
    }
}
