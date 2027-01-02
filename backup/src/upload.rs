//! The upload driver (roadmap 8.1c, `spec.md` §8 Continuous backup, Hashes): `STORE` first; per file `seal` → `put`
//! → `Verified::check` → a copy-verified record (`0x27`); then each record whose live files are all copied, in epoch
//! order, after `settle`. The queue is read from the manifest's snapshot when the first step opens the record cursor
//! from a listing of the bucket, then kept from step to step and changed by the records since (Q-280, Q-282, Q-12793).

use std::io;
use std::time::Duration;

use kvik_files::desc::FileRef;
use kvik_log::manifest::RecordPosition;
use kvik_sink_api::{SinkError, VerifyError};

use crate::DriverFuture;
use crate::envelope::EnvelopeError;
use crate::port::PortError;

mod behind;
mod driver;
mod mark;
mod probe;
mod queue;
#[cfg(any(test, feature = "test-support"))]
mod reference;
mod vouch;

pub use driver::Uploader;

/// Drives uploads one object at a time.
pub trait BackupDriver: Send {
    /// The attach checks (Q-162, Q-341): no other store's files, the key against the bucket's `STORE`, the probe
    /// of format A.17 with nonces from `random`, and no claim above the store's generation.
    fn probe<'a>(
        &'a mut self,
        random: &'a mut (dyn FnMut() -> u64 + Send),
    ) -> DriverFuture<'a, Result<(), Refused>>;
    /// Uploads at most one object; call again at once after [`Step::Progress`].
    fn step<'a>(&'a mut self, now: Duration) -> DriverFuture<'a, Step>;
    /// Where the uploads stand.
    fn progress(&self) -> Progress;
    /// Counts the queue of [`BackupDriver::progress`] again without calling the sink.
    fn recount(&mut self) {}
    /// The files whose local bytes failed their hash since the last call, also those the uploads go on without.
    fn take_damaged(&mut self) -> Vec<FileRef> {
        Vec::new()
    }
}

/// What one [`BackupDriver::step`] did.
#[derive(Debug)]
#[non_exhaustive]
pub enum Step {
    /// An object was uploaded or a record appended.
    Progress,
    /// Nothing is queued.
    Idle,
    /// A provisional rebuild holds uploads.
    Held,
    /// A transient sink fault: call again after `after`.
    Retry {
        /// How long to wait.
        after: Duration,
        /// The fault.
        error: SinkError,
    },
    /// Uploads cannot continue.
    Failed(UploadError),
}

/// Why a bucket is refused at attach.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Refused {
    /// The bucket ignores conditional writes.
    #[error("the bucket does not honour conditional writes")]
    NoConditionalWrites,
    /// The bucket does not check or report checksums.
    #[error("the bucket does not check checksums")]
    NoChecksums,
    /// The bucket holds another store's files.
    #[error("the bucket holds another store's files")]
    OtherStore {
        /// That store's id.
        store_id: [u8; 16],
    },
    /// The bucket's `STORE` was sealed with another key.
    #[error("the bucket's store was sealed with another key")]
    WrongKey,
    /// The bucket holds no `STORE` while the manifest records copies in it or a restore from it.
    #[error("the bucket holds no store descriptor, but the manifest records a backup in it")]
    BackupMissing,
    /// A restore claimed a generation above the store's (`spec.md` §8 Generations; Q-265).
    #[error("generation {by} was claimed by a restore")]
    Superseded {
        /// The highest generation claimed.
        by: u32,
    },
    /// The object under the claim key of a generation above the store's is no claim of this store (Q-13173).
    #[error(
        "the object under the claim key of generation {generation} is not a claim of this store"
    )]
    ForeignClaim {
        /// The generation.
        generation: u32,
    },
    /// The sink failed.
    #[error(transparent)]
    Sink(#[from] SinkError),
}

/// Why uploads stopped.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum UploadError {
    /// The manifest port failed.
    #[error(transparent)]
    Port(#[from] PortError),
    /// Reading the store's descriptor, or encoding a record, failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Reading the local file of an upload failed.
    #[error("file {file:?} cannot be read: {source}")]
    Unreadable {
        /// The file.
        file: FileRef,
        /// Why.
        source: io::Error,
    },
    /// Sealing failed.
    #[error(transparent)]
    Envelope(#[from] EnvelopeError),
    /// A record in the bucket does not open or decode, or is larger than the sink reads (Q-13168).
    #[error("{key}: {reason}")]
    Object {
        /// Its key.
        key: String,
        /// Why.
        reason: String,
    },
    /// A local file's plaintext hash is not its description's.
    #[error("file {file:?} does not have its recorded hash")]
    LocalHash {
        /// The file.
        file: FileRef,
    },
    /// A local file, or its sealed object, is larger than `max_object` (backup-81d 3.6).
    #[error("file {file:?} is {size} bytes, above the largest object")]
    TooLarge {
        /// The file.
        file: FileRef,
        /// The size found: the file's, or its sealed object's.
        size: u64,
    },
    /// The bucket reported other content than was uploaded.
    #[error(transparent)]
    Verify(#[from] VerifyError),
    /// The latest last-uploaded marker is of a version this build does not read: a later build wrote it, and an
    /// earlier version put after it would undo what it says (format A.17; Q-960).
    #[error(
        "last-uploaded marker {sequence} is of version {version}, which this build does not read"
    )]
    MarkerVersion {
        /// The marker's sequence number.
        sequence: u64,
        /// Its version.
        version: u16,
    },
    /// A restore claimed a generation above the store's: uploads stop for good and the store becomes read-only
    /// (`spec.md` §8 Generations; Q-265).
    #[error("generation {by} was claimed by a restore")]
    Superseded {
        /// The highest generation claimed.
        by: u32,
    },
    /// The object under the claim key of a generation above the store's does not open as its claim. Not kept: uploads
    /// go on once it is gone (Q-13036).
    #[error("{key}: not a claim of this store for generation {generation}")]
    ForeignClaim {
        /// The generation.
        generation: u32,
        /// The object's key.
        key: String,
    },
    /// The store's directory and its bucket no longer describe one history: the bucket holds a record above the
    /// manifest's last, a record unlike the manifest's of the same epoch, or (epoch 0) no claim of the store's
    /// generation. Kept for the life of the process; a restore from the bucket is the way out (Q-10411, Q-10412).
    #[error("the store and its bucket have diverged at record {epoch}")]
    Diverged {
        /// The epoch where it was found; 0 for the claim.
        epoch: u64,
    },
}

/// Where the uploads stand; "stalled" is the caller's rule over `failing_since`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    /// The last position whose file, sealed-segment and copy-verified records are all uploaded; a segment that can
    /// never go up, released and judged lost or given up as damaged here, counts while uploaded compacted files or
    /// uploaded losses hold its positions, though a restore still records them lost (Q-13558, Q-13889).
    pub backed_up_through: Option<RecordPosition>,
    /// The epoch of the latest marker followed by a read that found no higher claim: what a restore with default
    /// options reads at least (backup design A1.4). 0 until this run has read the bucket.
    pub marked_through: u64,
    /// Files queued.
    pub queued_files: u64,
    /// Bytes queued.
    pub queued_bytes: u64,
    /// Records queued.
    pub queued_records: u64,
    /// At least the bytes the manifest of a restore from this backup takes once all of it is uploaded
    /// ([`kvik_files::restore::record_bytes`]; Q-13746).
    pub restore_bytes: u64,
    /// The log segments the uploads go on without whose local file is gone, until it is back or released (Q-13889).
    pub given_up_absent: Vec<FileRef>,
    /// Files uploaded.
    pub uploaded_files: u64,
    /// Bytes uploaded.
    pub uploaded_bytes: u64,
    /// Retries.
    pub retries: u64,
    /// When the current run of failures began; it lasts while a file whose local bytes do not read is left behind.
    pub failing_since: Option<Duration>,
    /// The last error.
    pub last_error: Option<String>,
}

/// The upload driver's limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadConfig {
    /// The largest object the sink takes.
    pub max_object: u64,
    /// The first retry delay.
    pub retry_first: Duration,
    /// The longest retry delay.
    pub retry_max: Duration,
}
