//! Errors (`docs/api.md` Errors): a refusal of one reading, waiting
//! (back-pressure) and a fault are distinct. None of these types is `Clone`
//! or `PartialEq`, so that variants can carry I/O errors; compare with
//! `matches!`.

use std::io;
use std::path::PathBuf;

use crate::time::Timestamp;
use crate::types::Position;

/// Store ids in hexadecimal, at most 8, then how many more there are.
fn hex_ids(ids: &[[u8; 16]]) -> String {
    const SHOWN: usize = 8;
    let hex = |id: &[u8; 16]| id.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let mut v: Vec<String> = ids.iter().take(SHOWN).map(hex).collect();
    if ids.len() > SHOWN {
        v.push(format!("and {} more", ids.len() - SHOWN));
    }
    v.join(", ")
}

/// Why one reading was refused; reported per index in
/// [`Ack`](crate::Ack) and counted per series.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, thiserror::Error)]
#[non_exhaustive]
pub enum Refusal {
    /// No series with this id.
    #[error("unknown series")]
    UnknownSeries,
    /// The series is retired and `t` is at or after its retirement time.
    #[error("series is retired")]
    Retired,
    /// The value does not fit the series' kind and value type.
    #[error("value does not fit the series")]
    WrongType,
    /// A state index outside the series' declared names.
    #[error("state index outside the declared names")]
    StateOutOfRange,
    /// Text longer than 255 bytes.
    #[error("text longer than 255 bytes")]
    TextTooLong,
    /// A reading of a versioned series without `changed_at` (spec §2.2).
    #[error("changed_at missing on a versioned series")]
    ChangedAtMissing,
    /// A reading with `changed_at` on a series that is not versioned.
    #[error("changed_at on a series that is not versioned")]
    ChangedAtUnexpected,
    /// `revise` intent on a versioned series (spec §2.4).
    #[error("revise on a versioned series")]
    ReviseOnVersioned,
    /// A `changed_at` above `i64::MAX` on a series of `changed_at kind` `time` (spec §2.2, Q-195).
    #[error("changed_at of kind time above i64::MAX")]
    ChangedAtOutOfRange,
    /// A reading of an interval series whose `t` is not an interval start.
    #[error("t is not an interval start")]
    OffPhase,
    /// A consumer emitted a reading on a series outside its `emits`.
    #[error("series not in the consumer's emits")]
    NotDeclared,
    /// More decimal places than the series' scale, under the policy
    /// `ExcessPrecision::Refuse` (spec §2.1).
    #[doc(hidden)]
    #[error("needs decimal scale {scale_needed}")]
    ExcessPrecision {
        /// The scale the value needs.
        scale_needed: u8,
    },
}

/// Why an emit waits (spec §3 Back-pressure, §2.5): neither a refusal nor a
/// fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, thiserror::Error)]
#[non_exhaustive]
pub enum Wait {
    /// The ingest queue is full.
    #[error("ingest queue full")]
    QueueFull,
    /// Free space is below the critical mark.
    #[error("disk below the critical mark")]
    DiskFull,
    /// A host-stamped reading while the clock is not synchronised.
    #[error("host clock not synchronised")]
    UnsyncedClock,
    /// Segments wait to be sealed: 8 seals are blocked (Q-115 (n)).
    #[error("segment seals blocked")]
    SealBlocked,
    /// A definition, a change of a series or of the site zone, or a routing change is being committed, and the next
    /// call is decided after it (Q-202). Never with the model backend.
    #[error("an entry is being committed")]
    EntryInProgress,
}

/// A fault: a failed write or sync. The store is read-only after one.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Fault {
    /// An I/O operation failed.
    #[error("{op} on {path:?} failed: {kind}")]
    Io {
        /// The operation.
        op: &'static str,
        /// The file.
        path: PathBuf,
        /// The error kind.
        kind: io::ErrorKind,
    },
    /// A sync failed.
    #[error("sync of {path:?} failed")]
    SyncFailed {
        /// The file.
        path: PathBuf,
    },
    /// No space left.
    #[error("no space for {path:?}")]
    NoSpace {
        /// The file.
        path: PathBuf,
    },
    /// The store is a drill's restore: writes are refused.
    #[error("the store is a restore drill")]
    Drill,
    /// A restore claimed a higher generation in the attached bucket: this store is retired (spec §8 Generations).
    #[error("superseded by the restore that claimed generation {generation}")]
    Superseded {
        /// The highest generation claimed.
        generation: u32,
    },
}

/// The error of one emit call; nothing was queued unless it says otherwise.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EmitError {
    /// Back-pressure, from `try_emit` only: nothing was queued.
    #[error("busy: {0}")]
    Busy(Wait),
    /// Over the call limits: at most `min(65,536, limits.ingest_queue)`
    /// readings and 8 MiB of data blocks encoded alone (Q-111); the caller splits.
    #[error("call too large: {readings} readings, about {bytes} bytes")]
    TooLarge {
        /// Readings in the call.
        readings: usize,
        /// Estimated bytes of the call's data blocks encoded alone.
        bytes: usize,
    },
    /// The store is read-only after a fault.
    #[error("read-only: {0}")]
    ReadOnly(Fault),
    /// The store is shut down.
    #[error("the store is closed")]
    Closed,
    /// The batch may or may not be stored; never acknowledged.
    #[error("outcome unknown: {0}")]
    OutcomeUnknown(Fault),
}

/// The error of opening a store or a reader.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OpenError {
    /// Another writer holds the directory, also in this process.
    #[error("another writer holds the store directory")]
    Locked,
    /// No store in the directory (and `create_if_missing` is off, or this is
    /// a reader).
    #[error("not a store")]
    NotAStore,
    /// A sealed log segment's header disagrees with its file name.
    #[error("{detail}")]
    Misnamed {
        /// The file.
        file: PathBuf,
        /// The field that disagrees and both values.
        detail: String,
    },
    /// A file has a newer major format version or an unknown critical
    /// element.
    #[error("{file:?}: {detail}")]
    UnsupportedFormat {
        /// The file.
        file: PathBuf,
        /// The file's major version, or the mark's own version for `log/MARK`.
        found: u32,
        /// The version supported; equal to `found` when an addition within the major version, or a file of another kind or
        /// store, was refused (Q-13278).
        supported: u32,
        /// The file offset of the refused structure, where there is one.
        offset: Option<u64>,
        /// What was refused.
        detail: String,
    },
    /// A start that could not use the registry file after a release meets a series the kept log does not define:
    /// rebuilding the registry from the kept log would lose it (chunk track design §6.2 C3e2, Q-4340).
    #[error(
        "{file:?} names series {series}; the start could not use the registry file and the kept log does not define it"
    )]
    RegistryMissing {
        /// The compacted file, the registry directory, or the last log segment passed over (Q-13021).
        file: PathBuf,
        /// The series id it names; 0 for a start past unreadable segments that compacted files do not cover (Q-7770).
        series: u32,
    },
    /// The configured site zone is not the zone in force.
    #[error("site zone {configured} configured, but {in_force} is in force")]
    SiteZoneMismatch {
        /// The configured zone.
        configured: String,
        /// The zone in force.
        in_force: String,
    },
    /// The site zone is not in the tzdata release.
    #[error("unknown time zone")]
    UnknownZone,
    /// A file is corrupt.
    #[error("{file:?} is corrupt")]
    Corrupt {
        /// The file.
        file: PathBuf,
    },
    /// A record of the manifest is corrupt, and it is not rebuilt while a log segment that it accounts for is damaged:
    /// the rebuild could drop what the segment holds. Put the segment's bytes back from a copy, or, with `lost_whole`,
    /// move its file out of `log/`; then open the store again.
    #[error(
        "{file:?} is corrupt and is not rebuilt while the segment {segment:?} is damaged: put the segment's bytes back{}",
        if *.lost_whole { ", or move its file away, as recorded losses hold all of it" } else { " from a copy" }
    )]
    CorruptBesideDamaged {
        /// The manifest.
        file: PathBuf,
        /// The damaged segment, the first of them.
        segment: PathBuf,
        /// Recorded losses hold every position of the segment.
        lost_whole: bool,
    },
    /// A reader could not read the mark.
    #[error("mark unreadable")]
    MarkUnreadable,
    /// A restore into the directory has not finished: `files_left` files are neither installed nor recorded lost,
    /// or its generation's first mark is not written; run `Store::restore` again (restore-83 A.1).
    #[error("the restore has not finished: {files_left} files left")]
    RestoreUnfinished {
        /// Files left.
        files_left: u64,
    },
    /// A configuration value is out of its limits.
    #[error("configuration {key}: {reason}")]
    Config {
        /// The key.
        key: &'static str,
        /// Why.
        reason: String,
    },
    /// I/O failed.
    #[error("I/O on {path:?}: {source}")]
    Io {
        /// The path.
        path: PathBuf,
        /// The error.
        source: io::Error,
    },
}

/// The error of a call that appends an entry.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WriteError {
    /// The store is read-only after a fault.
    #[error("read-only: {0}")]
    ReadOnly(Fault),
    /// The store is shut down.
    #[error("the store is closed")]
    Closed,
    /// The entry may or may not be stored.
    #[error("outcome unknown: {0}")]
    OutcomeUnknown(Fault),
    /// `acknowledge_manifest_rebuild` while the rebuild is provisional: refused until it is final (spec §7
    /// Manifest).
    #[error("the manifest rebuild is provisional and cannot be acknowledged until it is final")]
    NotFinal,
}

/// The error of [`Store::settle`](crate::Store::settle).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SettleError {
    /// The store is shut down, or shut down while the call ran.
    #[error("the store is closed")]
    Closed,
    /// The chunk job cannot reach the call's target (its `CompactionBehind` cause), the summary tree's start or
    /// checkpoint failed, or a release landed during the tree's pass (Q-12200); maintenance retries each as for its
    /// health reason, and a caller may call again.
    #[error("maintenance failed: {cause}")]
    Failed {
        /// The cause: `CompactionBehind`'s cause, or `Reason::TreeBehind`'s.
        cause: String,
    },
}

/// The error of a series definition or change.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DefineError {
    /// The series ceiling is reached.
    #[error("series ceiling of {limit} reached")]
    Ceiling {
        /// The ceiling.
        limit: u32,
    },
    /// The name belongs to a live series, or another series uses the alias.
    #[error("name in use")]
    NameInUse,
    /// The name is in use with a different definition.
    #[error("conflicts with the live series' {field}")]
    Conflict {
        /// The differing field.
        field: &'static str,
    },
    /// A field is invalid.
    #[error("invalid {field}: {reason}")]
    Invalid {
        /// The field.
        field: &'static str,
        /// Why.
        reason: String,
    },
    /// A zone is not in the tzdata release.
    #[error("unknown time zone")]
    UnknownZone,
    /// No such series.
    #[error("unknown series")]
    UnknownSeries,
    /// The series is retired.
    #[error("series is retired")]
    Retired,
    /// A scale raise that does not raise.
    #[doc(hidden)]
    #[error("scale not raised: currently {current}")]
    ScaleNotRaised {
        /// The current scale.
        current: u8,
    },
    /// The largest stored magnitude would overflow at the new scale.
    #[doc(hidden)]
    #[error("scale overflow: largest magnitude {largest_magnitude}")]
    ScaleOverflow {
        /// The largest magnitude stored.
        largest_magnitude: i64,
    },
    /// Writing the entry failed.
    #[error(transparent)]
    Write(#[from] WriteError),
    /// An alias would close a routing cycle between consumers (spec §4 Routing), named consumer by consumer.
    #[error("routing cycle: {0}")]
    RouteCycle(String),
    /// Named by the interface but not supported by the current backend.
    #[error("not supported yet: {what}")]
    NotSupportedYet {
        /// What.
        what: &'static str,
    },
}

/// The error of a read.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum QueryError {
    /// No such series.
    #[error("unknown series")]
    UnknownSeries,
    /// No span over local detail remains (spec §6 Old spans).
    #[error("detail not local")]
    DetailNotLocal {
        /// Where local detail starts, if anywhere.
        local_from: Option<Timestamp>,
    },
    /// The aggregate does not apply to the series (spec §6 Aggregates).
    #[error("aggregate refused: {reason}")]
    AggregateRefused {
        /// Why.
        reason: String,
    },
    /// A zone is not in the tzdata release.
    #[error("unknown time zone")]
    UnknownZone,
    /// Not available from this handle or backend.
    #[error("not available: {reason}")]
    NotAvailable {
        /// Why.
        reason: String,
    },
    /// The range touches a lost range.
    #[error("lost range {id}")]
    LostRange {
        /// The loss's identity.
        id: Position,
    },
    /// The mark could not be read.
    #[error("mark unreadable")]
    MarkUnreadable,
    /// A file has a newer major format version or an unknown critical element: a version refusal, never damage.
    #[error("{file:?}: {detail}")]
    UnsupportedFormat {
        /// The file.
        file: PathBuf,
        /// The file's major version, or the mark's own version for `log/MARK`.
        found: u32,
        /// The version supported; equal to `found` when an addition within the major version, or a file of another kind or
        /// store, was refused (Q-13278).
        supported: u32,
        /// The file offset of the refused structure, where there is one.
        offset: Option<u64>,
        /// What was refused.
        detail: String,
    },
    /// A sealed log segment's header disagrees with its file name (`format.md` A.12), found when the read first needed
    /// it: nothing was taken from it.
    #[error("{detail}")]
    Misnamed {
        /// The file.
        file: PathBuf,
        /// The field that disagrees and both values.
        detail: String,
    },
    /// A file is corrupt.
    #[error("{file:?} is corrupt")]
    Corrupt {
        /// The file.
        file: PathBuf,
    },
    /// I/O failed.
    #[error("I/O on {path:?}: {source}")]
    Io {
        /// The path.
        path: PathBuf,
        /// The error.
        source: io::Error,
    },
    /// The query is malformed, such as a window whose start is not before its
    /// end or a date that does not exist.
    #[error("invalid query: {reason}")]
    Invalid {
        /// Why.
        reason: String,
    },
    /// A live-only shape given to a static read, or a static-only shape opened live (`docs/api.md` Reading).
    #[error("{shape} is not served {how}")]
    NotLive {
        /// The query's shape, such as `Tail`.
        shape: &'static str,
        /// `"live"` or `"by a static read"`.
        how: &'static str,
    },
    /// A live read whose readings would not fit one grant of the reader's cap (the query design's Q-8339).
    #[error("read too large: {readings} readings, about {bytes} bytes")]
    WindowTooLarge {
        /// Readings in the read.
        readings: usize,
        /// Their bytes held in memory.
        bytes: usize,
    },
    /// The store was stopped and its data is gone (never with the model
    /// backend after a shutdown, which keeps it readable).
    #[error("the store is closed")]
    Closed,
    /// The read's cut ended before the read did (spec §7 Readers): held for
    /// `cut_max_age`, its lease found gone or changed, or the mark's reset
    /// stamp changed twice during one call (Q-850). Nothing of the read is
    /// returned; start it again.
    #[error("the read's cut expired; start it again")]
    CutExpired,
    /// Every query slot stayed taken for `admission_wait` (the query design's §3.4): the call read nothing and holds
    /// nothing. `running` is the heavy reads seen holding a slot.
    #[error("{running} heavy reads hold every query slot; retry after {retry_after:?}")]
    Busy {
        /// Heavy reads seen holding a slot.
        running: u32,
        /// When a retry may find a slot free.
        retry_after: std::time::Duration,
    },
    /// The series directories cover too little of the log for this reader (`format.md` A.18): more than 64 MiB of
    /// sealed segments (or more than the longest sealed segment) lie past them. Retry: a running writer covers
    /// them; or read with `ReaderConfig::scan_uncovered` to read them anyway, slowly.
    #[error(
        "series directories cover the log only through {through:?}, {bytes} sealed bytes short; retry, or read with scan_uncovered"
    )]
    DirectoryUnavailable {
        /// The position the directory covers through; `None` when no directory is usable.
        through: Option<Position>,
        /// The sealed bytes past it.
        bytes: u64,
    },
    /// The read would scan more than `ReaderConfig::max_scan` facts (the query design's P6): refused before its first
    /// pass on the estimate, or ending mid-stream once the facts read pass it. The estimate can run high, so a read
    /// whose true count is at or below `max_scan` can be refused; raise `max_scan` for it (Q-11320).
    #[error("the read scans {facts} facts, above max_scan")]
    TooLarge {
        /// Before the first pass, the facts estimated; during the read, the facts counted so far.
        facts: u64,
    },
    /// A stream its consumer left unread for 10 s gave its query slot up (the query design's §3.4); start it again.
    #[error("the stream was idle and gave its query slot up; start it again")]
    Idle,
    /// A `Tail` from a saved point that the resets since leave unknown (spec §7 Readers; Q-10782): start again.
    #[error("the saved point is unknown after a reset; start again")]
    UnknownPoint,
}

/// The error of a consumer call, funnel compilation errors included
/// ([`ConsumerError::Route`], [`ConsumerError::RouteCycle`]).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConsumerError {
    /// The store is shut down.
    #[error("the store is closed")]
    Closed,
    /// A handle for this consumer is already live.
    #[error("consumer {0:?} already has a live handle")]
    InUse(String),
    /// Every consumer slot is taken.
    #[error("all {0} consumer slots are taken")]
    TooManyConsumers(usize),
    /// A funnel names a series that does not exist.
    #[error("unknown series")]
    UnknownSeries,
    /// A routing change is refused (spec §4, §6 Cadence).
    #[error("route refused: {0}")]
    Route(String),
    /// A name pattern, in a funnel or in `emits`, is refused when routes are
    /// compiled (spec §4 Funnel).
    #[error("pattern refused: {0}")]
    Pattern(PatternError),
    /// A route or a change of `emits` would close a cycle between consumers
    /// (spec §4 Routing; an alias that would is [`DefineError::RouteCycle`]).
    /// Not produced by the model backend, which accepts only consumers that
    /// emit nothing.
    #[error("routing cycle: {0}")]
    RouteCycle(String),
    /// The saved point of a `start: position` is unknown (spec §4 Resync, §7
    /// Readers): the consumer is not registered; start it now or at a time.
    #[error("the saved point is unknown; start now or at a time")]
    UnknownPoint,
    /// The position before a `start: time` cannot be found: a compacted file that may hold it cannot be read (spec
    /// §2.3 As-of time; Q-8082).
    #[error("not available: {reason}")]
    NotAvailable {
        /// Why.
        reason: String,
    },
    /// A confirmation names a delivery that was not received.
    #[error("confirmation of a delivery that was not received")]
    BadConfirm,
    /// A gate is refused (spec §6 Gates).
    #[error("gate refused: {0}")]
    Gate(#[from] crate::gate::GateError),
    /// Writing the routing entry failed.
    #[error(transparent)]
    Write(#[from] WriteError),
    /// Named by the interface but not supported by the current backend.
    #[error("not supported yet: {what}")]
    NotSupportedYet {
        /// What.
        what: &'static str,
    },
}

/// Why a name pattern is refused (spec §4 Funnel): a pattern has the three
/// `/`-separated segments of a name, each a literal or `*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PatternError {
    /// Longer than 255 bytes (`format.md` A.6 field 55).
    #[error("{len} bytes, more than 255")]
    TooLong {
        /// Its length in bytes.
        len: usize,
    },
    /// Not three segments.
    #[error("{found} segments, not 3")]
    Segments {
        /// How many it has.
        found: usize,
    },
    /// A segment is empty.
    #[error("an empty segment")]
    EmptySegment,
    /// A `*` inside a segment: `*` matches one whole segment only.
    #[error("`*` inside a segment")]
    PartialWildcard,
}

/// The error of backup, restore and rebuild calls, settled with roadmap 8.2.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BackupError {
    /// Not supported by the current backend.
    #[error("not supported yet: {what}")]
    NotSupportedYet {
        /// What.
        what: &'static str,
    },
    /// The backup sink failed.
    #[error("backup sink: {0}")]
    Sink(#[from] crate::SinkError),
    /// The bucket is refused at attach.
    #[error("backup refused: {0}")]
    Refused(crate::BackupRefusal),
    /// The bucket's objects were sealed with another key.
    #[error("the bucket was sealed with another key")]
    WrongKey,
    /// The restore directory holds files and no restore record.
    #[error("the restore directory is not empty")]
    NotEmpty,
    /// The directory holds a full restore whose store has been opened for writing since; nothing was changed.
    #[error(
        "the directory holds a restored store (generation {generation}) that has been in service since; nothing was changed"
    )]
    InService {
        /// The generation the restore started.
        generation: u32,
    },
    /// The restore directory lies inside another store's; nothing was created (Q-13560).
    #[error("the restore directory lies inside the store in {}", .store.display())]
    InsideStore {
        /// The directory of that store.
        store: PathBuf,
    },
    /// The bucket holds no store.
    #[error("the bucket holds no store")]
    NoStore,
    /// The store is read-only: a rebuild writes its marker and the trees.
    #[error("the store is read-only: {0}")]
    ReadOnly(Fault),
    /// A rebuild could not finish; the next start or call takes it up again (restore design 4.4).
    #[error("rebuild: {cause}")]
    Rebuild {
        /// What failed.
        cause: String,
    },
    /// Another restore claimed a higher generation.
    #[error("generation {generation} was claimed by another restore")]
    Superseded {
        /// The higher generation.
        generation: u32,
    },
    /// A sink is attached already.
    #[error("a backup sink is attached already")]
    AlreadyAttached,
    /// A restore cannot continue past a file.
    #[error("restore of file {file_id} failed: {reason}")]
    RestoreFailed {
        /// The file.
        file_id: u64,
        /// Why.
        reason: String,
    },
    /// Refused in a drill's store.
    #[error("refused in a drill")]
    Drill,
    /// The bucket holds more than one store.
    #[error("the bucket holds {} stores: {}", store_ids.len(), hex_ids(store_ids))]
    SeveralStores {
        /// Their ids.
        store_ids: Vec<[u8; 16]>,
    },
    /// A record of the generation read names a predecessor the bucket does not report (Q-611).
    #[error("generation {generation}'s record {epoch} breaks the chain of its records")]
    BrokenChain {
        /// The generation.
        generation: u32,
        /// The record.
        epoch: u64,
    },
    /// The generation's last-uploaded marker refuses the restore (Q-614, Q-961).
    #[error("generation {generation}'s last-uploaded marker: {reason}")]
    Marker {
        /// The generation.
        generation: u32,
        /// Why.
        reason: String,
    },
    /// Another call holds the directory, also in this process.
    #[error("another call holds the store directory")]
    Locked,
    /// A local file operation failed.
    #[error("{op} on {path:?} failed: {kind}")]
    Io {
        /// The operation.
        op: &'static str,
        /// The file.
        path: PathBuf,
        /// The error kind.
        kind: io::ErrorKind,
    },
}

/// The fields of an `UnsupportedFormat` refusal of `file`: version found, version supported, offset, detail.
pub(crate) fn refusal(e: &kvik_log::FormatError) -> (u32, u32, Option<u64>, String) {
    let (found, supported) = e.versions();
    (found, supported, e.offset(), e.to_string())
}

impl OpenError {
    pub(crate) fn unsupported(file: PathBuf, e: &kvik_log::FormatError) -> Self {
        let (found, supported, offset, detail) = refusal(e);
        Self::UnsupportedFormat {
            file,
            found,
            supported,
            offset,
            detail,
        }
    }
}

impl QueryError {
    pub(crate) fn unsupported(file: PathBuf, e: &kvik_log::FormatError) -> Self {
        let (found, supported, offset, detail) = refusal(e);
        Self::UnsupportedFormat {
            file,
            found,
            supported,
            offset,
            detail,
        }
    }
}
