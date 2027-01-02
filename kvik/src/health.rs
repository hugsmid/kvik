//! Health, loss reports and statistics (spec §11; `docs/api.md` Health and
//! statistics).

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use crate::error::{Fault, Refusal, Wait};
use crate::time::{Span, Timestamp};
use crate::types::{Position, SeriesId};

mod attention;
mod hold;
mod scrub;
pub use attention::{Alert, CorruptionId, CorruptionReport};
pub use hold::ManifestHold;
pub use scrub::ScrubStats;

/// Health (spec §11).
#[derive(Debug)]
#[non_exhaustive]
pub enum Health {
    /// All well.
    Ok,
    /// Working, with reasons.
    Degraded {
        /// Reasons.
        reasons: Vec<Reason>,
    },
    /// Not accepting writes after a fault.
    ReadOnly {
        /// The fault.
        cause: Fault,
        /// Every reason.
        reasons: Vec<Reason>,
    },
    /// The writer was shut down (an addition of the model backend; readers
    /// keep reading).
    Closed,
}

/// A reason in a health report.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Reason {
    /// A lost range, held until acknowledged.
    DataLost(LossReport),
    /// At least `repair.suspect_after` corruptions, seen or not, within `repair.suspect_within` of now (`spec.md` §8
    /// Attention).
    StorageSuspect {
        /// How many.
        corruptions: u32,
        /// The window.
        within: Span,
    },
    /// Calls wait, for this reason.
    IngestWaiting(Wait),
    /// Free space below the low mark.
    DiskLow {
        /// Free bytes.
        free: u64,
    },
    /// Free space below the critical mark: ingest waits.
    DiskCritical {
        /// Free bytes.
        free: u64,
    },
    /// The disk refuses new files for lack of space that its free bytes do not show, such as free inodes or a quota:
    /// ingest waits, and the creation is tried again every second (`spec.md` §3 Segments).
    FilesRefused {
        /// Free bytes.
        free: u64,
    },
    /// The manifest, which every open reads whole and keeps every record of, has grown past 1 GiB: a longer
    /// `log.seal_interval` slows its growth. Nothing is wrong yet.
    ManifestLong {
        /// Its length.
        bytes: u64,
    },
    /// A file system is filling: a notice is information, a warning needs attention; neither changes behaviour
    /// (design retention-local-cold §3).
    DiskFilling {
        /// The store's paths on that file system.
        paths: Vec<PathKind>,
        /// The level held.
        level: FillLevel,
        /// Used share of the file system, when its total is known.
        used: Option<f64>,
        /// Free bytes.
        free: u64,
        /// Days until the low mark at the estimated growth, when known.
        days_left: Option<f32>,
    },
    /// A segment cannot be sealed.
    SealBlocked {
        /// The segment.
        file_id: u64,
    },
    /// A sealed segment that no manifest record lists fails its checks, so it is not backed up until it is
    /// listed as it stands; held while the store runs and raised again at each start until then (Q-221 (c), Q-13842). Also a listed segment the
    /// scheduled check found damaged, until a quarantine record names it (`spec.md` §8 Hashes).
    SegmentDamaged {
        /// The segment.
        file_id: u64,
    },
    /// A sealed segment that no manifest record lists has failed to open or read for as long as the retry wait
    /// takes to reach its cap, so it is not listed or backed up; held until a read succeeds (Q-640). Also a listed
    /// segment the scheduled check could not read, by the same rule, and at once one whose file is gone before its
    /// upload and that the backup goes on without (Q-13889).
    SegmentUnreadable {
        /// The segment.
        file_id: u64,
    },
    /// A damaged or unreadable sealed segment that no manifest record lists stops the listing of every later one of
    /// its generation: none of those is backed up, compacted or released (Q-13026). One per generation.
    ListingBlocked {
        /// The segment.
        file_id: u64,
        /// How many sealed segments wait behind it.
        waiting: u64,
    },
    /// A file in the log directory that is no part of the log: an identical copy of a segment under a further name, a
    /// file under the name of a segment not sealed yet or released, or one moved aside from there. The store passes over
    /// it and never deletes it. Named until the file is found gone (`format.md` A.12; Q-4162, Q-13694, Q-13836).
    StrayFile {
        /// Its path in the store directory, with `/` between the parts.
        file: String,
    },
    /// A reason from the log that this version does not name, in its debug form; degraded (Q-221 (d)).
    Other {
        /// The log's reason.
        reason: String,
    },
    /// A corrupt manifest record was rebuilt from the local files, until
    /// acknowledged.
    ManifestRebuilt {
        /// Its epoch.
        epoch: u64,
        /// Rebuilt while deep could not be reached, after
        /// `manifest.rebuild_wait` (spec §7 Manifest): all uploads,
        /// evictions and removals are held until deep answers, and the
        /// rebuild cannot be acknowledged until it is final.
        provisional: bool,
    },
    /// The manifest is held until the store opens again, so nothing is compacted, whether compaction is on
    /// or not (Q-13035).
    ManifestHeld {
        /// Why.
        cause: ManifestHold,
    },
    /// A series' source clock appears skewed (spec §9 row 5). Raised by the model backend only.
    ClockSkew(SeriesId),
    /// Uploads have failed, or one step has gone without an answer, for the stall limit.
    BackupStalled {
        /// When the failures, or the step, began.
        since: Timestamp,
        /// Files queued, as [`BackupStats::queued_files`].
        queued_files: u64,
        /// The last error.
        error: String,
    },
    /// The backup is near the size past which this version cannot restore it (spec §8 Restore step 1, Q-13746).
    RestoreLimitNear {
        /// At least what a restore of the backup writes to its manifest, in bytes.
        bytes: u64,
        /// The most a restore can write there.
        limit: u64,
    },
    /// The bucket was refused at attach.
    BackupRefused(BackupRefusal),
    /// A restore claimed a higher generation in the attached bucket: this store is retired and read-only until the
    /// process ends (spec §8 Generations; backup-81d 3.4).
    Superseded {
        /// The highest generation claimed.
        generation: u32,
    },
    /// A restore set positions aside; information, not degraded (Q-90).
    SetAside(SetAsideReport),
    /// The loss reports could not be read, so a loss may go unreported
    /// (spec §11 Health, Q-201).
    LossesUnknown {
        /// Why.
        error: String,
    },
    /// Local data could not be read where a decision needed it (spec §2.4, Q-750), or a damaged region no lost range
    /// records was passed over. The counts of decisions are this run's; damaged regions are counted at every start
    /// until each is repaired or recorded as lost (Q-755).
    LocalDataUnreadable {
        /// Readings recorded with a check unmade for want of local data, this run: the duplicate check, the
        /// lateness reference (Q-925), or both, each reading counted once.
        readings: u64,
        /// Deliveries flagged unchecked, this run, without those only a deferred window that the summary tree will end
        /// made so (Q-12928).
        deliveries: u64,
        /// Condition evaluations made without every fact they rest on, delivered or not, this run, without those only
        /// deferred until the summary tree answers (Q-12928).
        evaluations: u64,
        /// Damaged regions passed over that no lost range records: those the start passed over, and those met
        /// since by a consumer's read of the log that no loss this process reports stands for (Q-929).
        regions: u64,
    },
    /// Windows of funnels wider than 24 hours have had no value for more than two checkpoint intervals (30 minutes)
    /// together: the summary tree does not answer enough of them (spec §2.4, Q-12928). Cleared by the first evaluation
    /// that has a value.
    WindowDeferred {
        /// How many windows, each a series and a width; funnels that share one count once.
        windows: u64,
        /// The width of the one deferred longest.
        width: Duration,
        /// The time between the first and the latest of its deferrals in a row.
        lasting: Duration,
    },
    /// The summary tree's checkpoints are failing or overdue: reads stay correct, and slow down as they take more
    /// from facts (design 7.1b section 5).
    TreeBehind {
        /// Why: the last failed job's error, or how long no checkpoint has succeeded.
        cause: String,
    },
    /// A consumer's cursor file has been waiting on the disk for over a second. Nothing else waits for it but the
    /// calls that write one; while the store's own thread does, consumers waiting for a delivery are not woken
    /// (Q-13318, Q-13319).
    CursorWriteSlow {
        /// The consumer whose write, or wait for one, has lasted longest.
        consumer: String,
        /// How long.
        waited: Duration,
    },
    /// The chunk job is more than an hour behind the oldest listed segment it has not compacted; cleared below half
    /// an hour (compaction design §4 The lag limit).
    CompactionBehind {
        /// Now less the later of that segment's last commit and the writer's start.
        lag: Duration,
        /// Why.
        cause: CompactionCause,
    },
    /// A compacted file failed a reader's check or a read-back: reads over its range return an error until its copy is
    /// swapped in, it is made again (Q-13113) or the process restarts, after which its next read finds the damage again.
    CompactedFileDamaged {
        /// Its generation.
        generation: u32,
        /// Its `file_id`.
        file_id: u64,
        /// The first failure.
        error: String,
    },
}

// The floats in `DiskFilling` are never NaN for engine-built values (shares of a non-zero total, quotients by a positive
// rate); a caller-built variant carrying NaN breaks `Eq`.
impl Eq for Reason {}

impl Health {
    /// Whether a reason held needs the operator: a disk warning or a mark, or the writer is read-only (design
    /// retention-local-cold §3).
    pub fn needs_attention(&self) -> bool {
        match self {
            Health::Ok | Health::Closed => false,
            Health::ReadOnly { .. } => true,
            Health::Degraded { reasons } => reasons.iter().any(Reason::needs_attention),
        }
    }
}

impl Reason {
    /// Whether this reason needs the operator; only the disk ladder's reasons are graded so far.
    pub fn needs_attention(&self) -> bool {
        match self {
            Reason::DiskFilling { level, .. } => *level == FillLevel::Warning,
            Reason::SetAside(_) => false,
            _ => true,
        }
    }
}

/// A level of the disk ladder below the low mark (design retention-local-cold §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum FillLevel {
    /// Used ≥ 80 % or days left ≤ 30: information.
    Notice,
    /// Used ≥ 90 % or days left ≤ 7: needs attention.
    Warning,
}

/// Which of the store's paths a disk report is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PathKind {
    /// The hot tier: the store's directory.
    Hot,
    /// The cold tier.
    Cold,
    /// The mirror.
    Mirror,
}

/// Why the chunk job is behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CompactionCause {
    /// Ingest outruns the maintenance share.
    Share,
    /// A segment cannot be compacted.
    Stalled {
        /// The segment.
        file_id: u64,
    },
    /// The manifest holds runs in this process.
    Held,
    /// Free space would fall below the critical mark plus a segment.
    OutOfSpace,
    /// The last run or its publish failed; it is planned again after a minute (Q-4110).
    Failed,
    /// A step of the job panicked; it does no more work until the store is opened again (Q-4111).
    Stopped,
}

impl fmt::Display for CompactionCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CompactionCause::Share => f.write_str("behind the maintenance share"),
            CompactionCause::Stalled { file_id } => write!(f, "stalled at segment {file_id}"),
            CompactionCause::Held => f.write_str("held by the manifest"),
            CompactionCause::OutOfSpace => f.write_str("out of space"),
            CompactionCause::Failed => f.write_str("the last run failed"),
            CompactionCause::Stopped => f.write_str("stopped by a panic until the next open"),
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::DataLost(r) => write!(f, "data lost at {}", r.identity),
            Reason::IngestWaiting(w) => write!(f, "ingest waiting: {w}"),
            Reason::DiskLow { free } => write!(f, "free space low: {free} bytes"),
            Reason::DiskCritical { free } => write!(f, "free space critical: {free} bytes"),
            Reason::FilesRefused { free } => write!(
                f,
                "the disk refuses new files, out of inodes or over a quota: {free} bytes free"
            ),
            Reason::ManifestLong { bytes } => write!(f, "manifest long: {bytes} bytes"),
            Reason::DiskFilling {
                level,
                used,
                free,
                days_left,
                ..
            } => {
                write!(f, "disk filling ({level:?}): {free} bytes free")?;
                if let Some(u) = used {
                    write!(f, ", {:.1} % used", u * 100.0)?;
                }
                if let Some(d) = days_left {
                    write!(f, ", {d:.1} days left")?;
                }
                Ok(())
            }
            Reason::SealBlocked { file_id } => write!(f, "segment {file_id} cannot be sealed"),
            Reason::SegmentDamaged { file_id } => write!(f, "sealed segment {file_id} is damaged"),
            Reason::SegmentUnreadable { file_id } => {
                write!(f, "sealed segment {file_id} cannot be read")
            }
            Reason::ListingBlocked { file_id, waiting } => write!(
                f,
                "segment {file_id} stops the listing; {waiting} sealed segments behind it are not backed up, compacted \
                 or released"
            ),
            Reason::StrayFile { file } => write!(f, "stray file, no part of the log: {file}"),
            Reason::Other { reason } => write!(f, "log reason {reason}"),
            Reason::ManifestRebuilt { epoch, provisional } => {
                let how = if *provisional { " provisionally" } else { "" };
                write!(f, "manifest record of epoch {epoch} rebuilt{how}")
            }
            Reason::ManifestHeld { cause } => write!(f, "manifest held: {cause}"),
            Reason::ClockSkew(s) => write!(f, "the source clock of {s} appears skewed"),
            Reason::BackupStalled {
                queued_files,
                error,
                ..
            } => write!(
                f,
                "backup stalled with {queued_files} files queued: {error}"
            ),
            Reason::RestoreLimitNear { bytes, limit } => write!(
                f,
                "the backup will soon be too large to restore: a restore writes a list of {bytes} bytes, and none \
                 is possible once it is over {limit} bytes"
            ),
            Reason::BackupRefused(r) => write!(f, "backup refused: {r}"),
            Reason::Superseded { generation } => {
                write!(
                    f,
                    "superseded by the restore that claimed generation {generation}"
                )
            }
            Reason::StorageSuspect {
                corruptions,
                within,
            } => write!(
                f,
                "storage suspect: {corruptions} corruptions within {} s",
                within.unsigned_abs().as_secs()
            ),
            Reason::SetAside(r) => write!(f, "positions {} to {} set aside", r.first, r.last),
            Reason::LossesUnknown { error } => write!(f, "loss reports unreadable: {error}"),
            Reason::LocalDataUnreadable {
                readings,
                deliveries,
                evaluations,
                regions,
            } => write!(
                f,
                "local data unreadable: {readings} readings recorded unchecked, {deliveries} deliveries and \
                 {evaluations} evaluations unchecked, {regions} damaged regions not recorded as lost"
            ),
            Reason::WindowDeferred {
                windows,
                width,
                lasting,
            } => write!(
                f,
                "{windows} windows wider than 24 h without a value until the summary tree answers: the one \
                 deferred longest is {} h wide, for {} s",
                (width.as_secs() / 360) as f64 / 10.0,
                lasting.as_secs()
            ),
            Reason::TreeBehind { cause } => write!(f, "summary tree behind: {cause}"),
            Reason::CursorWriteSlow { consumer, waited } => write!(
                f,
                "cursor file of {consumer} not written for {} s",
                waited.as_secs()
            ),
            Reason::CompactionBehind { lag, cause } => {
                write!(f, "compaction {} s behind: {cause}", lag.as_secs())
            }
            Reason::CompactedFileDamaged {
                generation,
                file_id,
                error,
            } => write!(
                f,
                "compacted file {generation:08x}-{file_id:016x} is damaged: {error}"
            ),
        }
    }
}

/// Why a bucket is refused at attach (spec §8 Deep).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BackupRefusal {
    /// The bucket ignores conditional writes.
    #[error("the bucket does not honour conditional writes")]
    NoConditionalWrites,
    /// The bucket does not check or report checksums.
    #[error("the bucket does not check checksums")]
    NoChecksums,
    /// The bucket holds another store's files.
    #[error("the bucket holds another store's files")]
    OtherStore,
    /// The bucket's store was sealed with another key.
    #[error("the bucket's store was sealed with another key")]
    WrongKey,
    /// The store released log segments before any backup copied them; a bucket cannot receive those positions
    /// (Q-10240).
    #[error("the store released log segments that no backup holds")]
    ReleasedLog,
    /// The bucket holds no store while the manifest records a backup in it or a restore from it.
    #[error("the bucket holds no store, but the manifest records a backup in it")]
    BackupMissing,
    /// The object under the claim key of a generation above the store's is not a claim of this store (Q-13173).
    #[error(
        "the object under the claim key of generation {generation} is not a claim of this store"
    )]
    ForeignClaim {
        /// The generation.
        generation: u32,
    },
}

/// The positions one restore record set aside (spec §8 Restore step 1).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SetAsideReport {
    /// The first position set aside.
    pub first: Position,
    /// The last position set aside.
    pub last: Position,
    /// Facts set aside.
    pub facts: u64,
    /// The first commit time set aside.
    pub commit_time_first: Timestamp,
    /// The last commit time set aside.
    pub commit_time_last: Timestamp,
}

/// Backup statistics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct BackupStats {
    /// A sink is attached.
    pub attached: bool,
    /// The last position whose files and records are all uploaded; a released segment judged lost in the bucket
    /// counts while uploaded compacted files hold its positions, though a restore still records them lost (Q-13558).
    pub backed_up_through: Option<Position>,
    /// Files queued: every file with no copy, sealed log segments no manifest record lists yet included, counted while
    /// the sink fails too.
    pub queued_files: u64,
    /// Bytes of those files.
    pub queued_bytes: u64,
    /// Manifest records queued, as of the last upload step.
    pub queued_records: u64,
    /// Files uploaded.
    pub uploaded_files: u64,
    /// Bytes uploaded.
    pub uploaded_bytes: u64,
    /// Retries.
    pub retries: u64,
    /// The scheduled check of the bucket.
    pub check: BucketCheckStats,
}

/// The scheduled check of the bucket (`spec.md` §8 Hashes): the pass times are kept across restarts, the rest counts
/// this process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct BucketCheckStats {
    /// When the latest pass started.
    pub pass_started: Option<Timestamp>,
    /// When the last complete pass ended.
    pub last_pass_completed: Option<Timestamp>,
    /// Copies the latest pass found in the bucket's listing.
    pub objects_checked: u64,
    /// Objects looked up one by one, those a listing left out and those asked for a damaged file.
    pub lookups: u64,
    /// Copies judged lost.
    pub lost: u64,
    /// Copies judged damaged: other content, or downloads that do not verify.
    pub corrupted: u64,
    /// Objects a pass downloaded and verified.
    pub sampled: u64,
    /// The bytes of those objects.
    pub sampled_bytes: u64,
    /// Objects the latest pass listed under a key a rebuild or a retirement left behind.
    pub superseded: u64,
    /// Objects the latest pass listed under a later restatement than any record gives.
    pub ahead: u64,
    /// Why the check's last step failed, until one succeeds.
    pub error: Option<String>,
}

/// Restore statistics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RestoreStats {
    /// What the latest restore restored, as [`Store::restore`](crate::Store::restore) returned it; `last_commit` is
    /// of the directory at the open. `None` in a store no restore made.
    pub report: Option<crate::RestoreReport>,
}

/// Whether a loss is certain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LossKind {
    /// Facts were lost.
    DataLost,
    /// A truncated tail may have held acknowledged facts.
    PossibleLoss,
}

/// What caused a loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LossCause {
    /// Corruption with no other copy.
    Corruption,
    /// A torn tail truncated at recovery.
    TruncatedTail,
    /// A file the bucket lost.
    LostInBucket,
    /// Content that failed validation.
    InvalidContent,
    /// Not known: a loss found again by a manifest rebuild whose cause no
    /// valid record or recovery entry gives (spec §7 Manifest).
    Unknown,
}

/// The state of the mark at recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MarkState {
    /// Readable.
    Readable,
    /// Missing.
    Missing,
    /// Unreadable.
    Unreadable,
    /// Stale.
    Stale,
}

/// A loss report (spec §11 Health).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LossReport {
    /// The first position of its range when first reported.
    pub identity: Position,
    /// Kind.
    pub kind: LossKind,
    /// Cause.
    pub cause: LossCause,
    /// First position lost, if known; for a file recorded lost, the file's first entry (Q-7023).
    pub first: Option<Position>,
    /// Last position lost, if known; for a file recorded lost, the file's last entry.
    pub last: Option<Position>,
    /// The file, if known.
    pub file_id: Option<u64>,
    /// Bytes.
    pub bytes: u64,
    /// Commit blocks still readable in it.
    pub readable_commit_blocks: u32,
    /// The mark's state.
    pub mark_state: MarkState,
    /// The boot identity of the mark.
    pub boot_id: Option<[u8; 16]>,
    /// Commit time of the batch before, if this reader knows it; until a start records the loss, readers may differ
    /// (Q-1071).
    pub commit_time_before: Option<Timestamp>,
    /// Commit time of the batch after.
    pub commit_time_after: Option<Timestamp>,
    /// Consumers whose cursor file was missing.
    pub cursors_missing: Vec<String>,
    /// Recorded in the manifest.
    pub recorded: bool,
    /// Closed, by any outcome: `state` is [`LossState::Closed`].
    pub acknowledged: bool,
    /// Identities of recorded losses folded into this one, ascending (Q-1102, Q-1108).
    pub absorbed: Vec<Position>,
    /// Where it stands in self-repair (`spec.md` §8 Self-repair); `None` for a [`LossKind::PossibleLoss`].
    pub state: Option<LossState>,
}

/// A request to send a lost range again (`spec.md` §8 Self-repair stage 2; `api.md` `repairs()`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResendRequest {
    /// The loss's identity.
    pub identity: Position,
    /// First lost position.
    pub first: Position,
    /// Last lost position.
    pub last: Position,
    /// The commit time of the batch before, if known: readings received after it.
    pub received_after: Option<Timestamp>,
    /// The commit time of the batch after, if known: readings received before it.
    pub received_before: Option<Timestamp>,
    /// When stage 2 ends by `repair.resend_wait`.
    pub until: Timestamp,
    /// Each series the range held with its span of `t`, if known; `None` is every series (Q-10258).
    pub series: Option<Vec<(crate::SeriesId, Timestamp, Timestamp)>>,
}

/// Where a `data_lost` stands in self-repair (`spec.md` §8 Self-repair).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LossState {
    /// Found, not yet recorded.
    Found,
    /// Recorded; a copy of its file may still be swapped in (stage 1).
    Copying,
    /// Offered for re-sending until `until` (stage 2).
    AwaitingResend {
        /// When stage 2 ends by `repair.resend_wait`.
        until: Timestamp,
    },
    /// Stage 2 ended under `repair.acknowledge = Manual`: waiting for `acknowledge_losses`.
    AwaitingOperator,
    /// Closed (stage 3).
    Closed(Closed),
}

/// How a loss was closed (`format.md` A.14 `0x24` field 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Closed {
    /// Its positions hold the same facts again, from a copy.
    Restored {
        /// The positions restored.
        positions: u64,
    },
    /// Its re-send stage ended.
    ResendEnded,
    /// By `acknowledge_losses`.
    Operator,
}

/// A jump of the wall clock measured against the monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClockJump {
    /// When it was seen (wall clock after the jump).
    pub at: Timestamp,
    /// By how much.
    pub by: Span,
}

/// Commit latency percentiles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Latency {
    /// Median.
    pub p50: Duration,
    /// 99th percentile.
    pub p99: Duration,
    /// Largest.
    pub max: Duration,
}

/// Ingest statistics.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct IngestStats {
    /// Readings queued now.
    pub queue_depth: usize,
    /// Why calls wait now, if any does: the log's own reason first, else the first in [`Wait`]'s order of those the
    /// waiting calls have.
    pub waiting: Option<Wait>,
    /// Calls waiting now, before they are queued: emits, definitions and other entries (Q-13308).
    pub waiting_calls: usize,
    /// Total time calls have waited, those waiting now included (not measured by the model backend).
    pub waited: Duration,
    /// Waits by reason, counted once a call; a `try_emit` that returns `Busy` counts as one.
    pub waits: BTreeMap<Wait, u64>,
    /// Batches committed.
    pub batches: u64,
    /// Log syncs.
    pub syncs: u64,
    /// Batch syncs held by the sync budget: times readings were queued with no sync in flight and the budget empty
    /// (spec §3 Group commit; zero with the model backend).
    pub sync_holds: u64,
    /// Total time those holds lasted (zero with the model backend).
    pub sync_hold_time: Duration,
    /// Commit latency (zero with the model backend).
    pub commit_latency: Latency,
    /// Readings the duplicate rule decided by the slow path: at or below the series' latest recorded `t`, outside
    /// the recent window and the revised-key index, so read from the local log (spec §2.4; zero with the model
    /// backend).
    pub slow_path: u64,
    /// The store's start read the kept log whole into memory, its read in parts having met a part that voids an
    /// earlier one (Q-752; false with the model backend).
    pub start_whole: bool,
    /// The store's start continued from the registry file and the series directory and read only the log above
    /// them (`spec.md` §3 Order of a start, seeded start; false with the model backend).
    pub start_seeded: bool,
    /// A seeded start's scan of the log below its seed for damage is still running: a loss there may still be
    /// reported (Q-1115; false with the model backend).
    pub start_scanning: bool,
    /// The positions between the last start's seed and the end of its log, those recorded as lost and a recovery
    /// entry's own included: an upper bound on what it replayed (Q-12716; 0 with no seed or nothing above it).
    pub positions_above_seed: u64,
}

/// How the mark is synced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum MarkSyncMode {
    /// On a timer.
    #[default]
    Interval,
    /// At every commit.
    EveryCommit {
        /// Why.
        reason: String,
    },
}

/// Log statistics.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct LogStats {
    /// The durable mark (in memory with the model backend).
    pub durable: Position,
    /// The position the mark file was last synced at.
    pub mark_synced: Position,
    /// How the mark is synced.
    pub mark_sync: MarkSyncMode,
    /// The open segment.
    pub open_file_id: Option<u64>,
    /// Sealed segments.
    pub sealed_segments: u64,
    /// Bytes in the log (model accounting).
    pub bytes: u64,
    /// The batch-sync interval in force (spec §3 Group commit); zero with the model backend, which does not sync.
    pub sync_interval: Duration,
    /// The batch-sync duration estimate, the least of the latest eight (Q-712); `None` before the first, and with
    /// the model backend.
    pub sync_time: Option<Duration>,
    /// Manifest records rebuilt from local files.
    pub manifest_rebuilds: u64,
}

/// Disk statistics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DiskStats {
    /// Free bytes (from the reference model's simulated disk with the model
    /// backend).
    pub free: u64,
    /// One entry per path of the store; empty with the model backend or with no free-space source.
    pub paths: Vec<PathStats>,
}

/// One path's file system, the store's share of it and its growth (design retention-local-cold §3).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct PathStats {
    /// Which path.
    pub kind: PathKind,
    /// Free bytes.
    pub free: u64,
    /// Total bytes; 0 is unknown.
    pub total: u64,
    /// Used share, when the total is known.
    pub used: Option<f64>,
    /// The store's own bytes on this path.
    pub store_bytes: u64,
    /// Estimated growth of the file system's used bytes per day, when known.
    pub growth_per_day: Option<u64>,
    /// Increase in used bytes over the last 24 hours.
    pub growth_last_24h: u64,
    /// Days until the low mark, when known.
    pub days_left: Option<f32>,
    /// Whether the path shares the hot path's device, when the platform says.
    pub same_device_as_hot: Option<bool>,
}

// Never NaN, as for `Reason`.
impl Eq for PathStats {}

/// Clock statistics. Measured by the model backend only: the durable backend leaves them at their default (Q-13032).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClockStats {
    /// Jumps seen.
    pub jumps: u64,
    /// The last jump.
    pub last: Option<ClockJump>,
}

/// Statistics: every refusal, drop, repeat and delay the specification
/// counts (spec §1.5, §11).
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Stats {
    /// Ingest.
    pub ingest: IngestStats,
    /// Log.
    pub log: LogStats,
    /// Disk.
    pub disk: DiskStats,
    /// Clock.
    pub clock: ClockStats,
    /// Delivery (durable backend).
    pub delivery: DeliveryStats,
    /// The maintenance thread's chunk job (durable backend; zero with no manifest writer).
    pub maintenance: MaintenanceStats,
    /// The latest restore (durable backend; default when the store was never restored).
    pub restore: RestoreStats,
    /// The scheduled check of local files.
    pub scrub: ScrubStats,
    /// Uploads (durable backend; default before an attach passes).
    pub backup: BackupStats,
}

/// The chunk job's work in this process, and the commit path's waits on the maintenance thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MaintenanceStats {
    /// Time spent in the job's steps.
    pub work_time: Duration,
    /// Bytes the job read from the device; manifest records are not counted.
    pub bytes_read: u64,
    /// Bytes the job wrote to the device; manifest records are not counted.
    pub bytes_written: u64,
    /// Runs published.
    pub runs: u64,
    /// Runs that failed or stalled once made, and publishes that failed.
    pub failed_runs: u64,
    /// Facts in the chunk files published.
    pub rows_compacted: u64,
    /// Bytes of the chunk files published.
    pub chunk_bytes: u64,
    /// Now less the later of the oldest waiting listed segment's last commit and the writer's start; zero while
    /// nothing waits.
    pub lag: Duration,
    /// The longest step.
    pub longest_step: Duration,
    /// The longest merge, during which no run starts (Q-12872).
    pub longest_merge: Duration,
    /// Segment creations ahead of use that waited for a maintenance step.
    pub creation_waits: Waits,
    /// Seals that waited for a maintenance step.
    pub seal_waits: Waits,
    /// Quarantined files whose repair failed in this process (Q-7639).
    pub repairs_failed: u64,
    /// Why the last repair failed.
    pub repair_error: Option<String>,
    /// Live quarantined files for which no repair can be formed, recounted at each plan (Q-7711).
    pub repairs_unavailable: u64,
    /// Log segments removed after compaction in this process (spec §7 Release).
    pub released_segments: u64,
    /// Their bytes.
    pub released_bytes: u64,
    /// Bytes of compacted log segments still local.
    pub awaiting_release_bytes: u64,
    /// Why the lowest of them waits: the precondition the release check named.
    pub awaiting_release: Option<String>,
    /// Releases held at the unlink after passing at the record: a statistic, not a fault.
    pub held_at_unlink: u64,
    /// Of `released_segments`, those under a retired file recorded lost (spec §7 Release item 4).
    pub released_under_file_loss: u64,
    /// Device read-backs whose cache drop the file system could not do: the holder is held for the process run, and a
    /// platform that cannot drop cached pages releases nothing (spec §7 Release, Q-4331, Q-4531).
    pub read_back_cache_kept: u64,
    /// Release steps that failed with an I/O error; each is tried again.
    pub release_errors: u64,
}

/// Waits of one kind, over the process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Waits {
    /// How many.
    pub count: u64,
    /// Their sum.
    pub total: Duration,
    /// The longest.
    pub longest: Duration,
}

impl Waits {
    pub(crate) fn of(t: kvik_log::writer::WaitTotals) -> Self {
        Self {
            count: t.count,
            total: t.total,
            longest: t.longest,
        }
    }
}

/// What taking the committed log for delivery met (durable backend; zero on the model backend).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeliveryStats {
    /// Reads of the log that failed and were tried again at the next one.
    pub refresh_errors: u64,
    /// Invalid regions below the durable mark the delivery reader passed over (`spec.md` §3 Recovery rule 2).
    pub corruptions: u64,
    /// Reads of the local log for facts outside the deliverer's recent window: a key's earlier facts, a series'
    /// facts before the window, the records a consumer behind needs, or an old batch's commit time.
    pub slow_path: u64,
    /// Deliveries decided without every fact they rest on, flagged `unchecked` (Q-750).
    pub unchecked: u64,
    /// Condition evaluations made without every fact they rest on, whether or not they delivered (Q-750).
    pub evaluations_unchecked: u64,
    /// Of those, evaluations of a window wider than 24 hours put off, without a value, until the summary tree can answer
    /// enough of it (Q-12926). They degrade health only where no tree can end it (Q-12928).
    pub window_deferred: u64,
    /// Damaged regions a consumer's read of the log passed over that the store's start had not (Q-750).
    pub regions_unread: u64,
    /// Transitions of gates and conditions judged while their consumer was behind or its queue full, and not
    /// delivered (spec §4 Overflow; Q-1396, Q-13232): one total over every consumer and funnel. The last one of a
    /// condition funnel is counted once the consumer has re-attached without being sent its state.
    pub transitions_not_delivered: u64,
    /// Starts whose gates were rebuilt from history rather than replayed (spec §6 Gates, Resume; Q-1392).
    pub gates_reseeded: u64,
    /// Resumes beyond `conditions.replay_max`, or from a checkpoint in a released segment: nothing was replayed, the
    /// resync alone sent (spec §6 Gates, Resume; Q-13407).
    pub transitions_not_replayed: u64,
    /// Checkpoint instances that named a gate or series not in force at the checkpoint, and gates in force there
    /// with no instance in it: dropped or reseeded at a resume (cond2 design §4.4).
    pub checkpoint_mismatch: u64,
    /// Gate judgements that failed (a history read) and were rebuilt by a reseed (Q-1881).
    pub gate_errors: u64,
    /// Series an `Each` gate at its 256 instances refused, once each time one started to match (Q-1143).
    pub instances_refused: u64,
    /// Window folds held for condition funnels with an operator and for window gates (live-54 §3.3, Q-9771).
    pub window_folds: u64,
    /// Units (minutes and their merges) those folds hold.
    pub window_units: u64,
    /// About the bytes those folds hold.
    pub window_bytes: u64,
    /// Reads of the deliverer's facts made by funnel window evaluations; a gate fold's reads show in `slow_path` only (Q-9852).
    pub window_reopens: u64,
    /// Window folds shed to stay within `limits.window_memory`; a shed fold reads its window at each evaluation, from
    /// the facts and, for a funnel, the summary tree where it answers (`docs/api.md`).
    pub window_shed: u64,
}

/// Per-series statistics.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct SeriesStats {
    /// Facts recorded.
    pub recorded: u64,
    /// Identical repeats dropped.
    pub duplicates_dropped: u64,
    /// Recorded although the duplicate check could not run.
    pub duplicates_unchecked: u64,
    /// Refusals by reason.
    pub refused: BTreeMap<Refusal, u64>,
    /// Facts outranked when committed.
    pub outranked_on_arrival: u64,
    /// Facts flagged late.
    pub late: u64,
    /// Facts flagged future.
    pub future: u64,
    /// Readings submitted as `Value::Absent`, recorded with quality bad
    /// whatever quality was supplied (spec §2.5).
    pub absent_supplied: u64,
    /// The greatest `t` over its recorded facts (an addition).
    pub latest_t: Option<Timestamp>,
    /// Counter regressions (spec §5.5; an addition). Counted by the model backend only; 0 on the durable backend.
    pub counter_regressions: u64,
}

/// Per-consumer statistics (a key of roadmap 5.x; an addition of the model
/// backend).
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct ConsumerStats {
    /// The durable cursor (in memory with the model backend).
    pub cursor: Position,
    /// The time since the commit of the first batch the consumer has not confirmed, zero with none: idle time before it
    /// and batches that hold nothing for the consumer do not count. While it catches up, or its first unconfirmed
    /// delivery is a resync, every batch above the cursor counts (Q-13679). `None` while the consumer has no cursor, and
    /// when that batch cannot be found in the local log (Q-13233).
    pub cursor_age: Option<Duration>,
    /// Whether it is catching up from the log.
    pub catching_up: bool,
    /// Funnels in force.
    pub funnels: usize,
    /// Deliveries handed out and not confirmed; at `limits.consumer_queue` nothing more is delivered.
    pub unconfirmed: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_totals_of_a_wait_are_carried_field_by_field() {
        let t = kvik_log::writer::WaitTotals {
            count: 3,
            total: Duration::from_secs(9),
            longest: Duration::from_secs(5),
        };
        let w = Waits::of(t);
        assert_eq!((w.count, w.total, w.longest), (3, t.total, t.longest));
    }
}
