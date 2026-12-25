//! A reader process (`spec.md` §7 Readers, `api.md` Reader processes): reads the log of a store while its writer,
//! in this or another process, writes it. It takes no lock and owns no thread; every call is blocking file I/O.
//!
//! What a reader trusts (`format.md` A.2, A.10, A.13):
//!
//! - **The mark, read at every refresh** through a descriptor kept open, opened by path again at a lease renewal due by age (in another process
//!   than the writer's) and whenever it does not give a valid mark (the mark is written in place, `format.md` A.10; Q-3281). Both slots
//!   are read and the valid slot with the higher counter wins; a slot of another store is invalid; with neither slot
//!   valid the reader reads again by path, 8 times, then returns [`ReaderError::MarkUnreadable`]. A missing mark is
//!   unreadable too (Q-118 (a)).
//! - **Nothing above the mark's offset.** The segment the mark points into is read only below the mark's offset,
//!   also once it is sealed or renamed; earlier segments are read whole, with what follows their last batch (a
//!   seal being written) left alone, and no batch above the mark's last position is taken from them. Below the
//!   mark, whatever is not a complete batch is corruption, passed by resynchronisation and reported.
//! - **The last batch it returned, checked again before every refresh.** A writer's restart never changes a
//!   complete batch below the mark it acts on, but that mark can be older than the one the reader read: a start
//!   after a page-cache loss on the same boot truncates the batch beyond the mark on disk (`spec.md` §3 Recovery
//!   rule 1, then a reset point), and a damaged tail is truncated under rule 3. Both write a recovery entry, which
//!   may lie below where the reader had reached; so the reader keeps a checksum over all the bytes of each of its
//!   recent batches, and when the last one no longer reads the same, it voids what it took above the last that
//!   does ([`VoidCause::Rewritten`]) and reads on from there, where the entry is.
//! - **The mark again after the scan.** If its reset stamp changed meanwhile, or it moved backwards, a start may have
//!   rewritten what was just read: the pass is discarded and returns nothing. Every start that removes a complete
//!   batch writes a recovery entry with a new stamp (`spec.md` §3 Recovery), so a changed stamp is the sign.
//! - **Recovery entries.** A reader that reads a recovery entry voids what it took above the entry's `after`
//!   (`spec.md` §7 Readers). [`ReaderState::stamp`] with `durable` is the saved point a later holder keeps; its
//!   check against the resets since is built with roadmap 5.3.
//!
//! Between refreshes a reader keeps the bytes of the segment it follows up to the mark, so that a refresh reads only
//! what is new: at most one segment's bytes per reader handle while it follows a segment. A whole-file read of an
//! earlier segment is freed when the refresh ends, and the kept bytes are freed when another segment is followed.
//!
//! A call's file work does not grow with the log (Q-852): one read of the mark (a second one only after a
//! pass that took something, the check above), the manifest checked by path and parsed only past what the reader
//! holds (`manifest`), the followed segment's new bytes, the last batch read again, and no directory listing once the
//! reader has caught up: later segments are opened by name, with a listing only if one is not found. The followed
//! segment's descriptor is kept between refreshes once the mark names a batch in it (recovery deletes no such
//! segment, Q-951), and dropped when another segment is followed, at a lease renewal due by age (in another process than the
//! writer's) and when a pass is discarded or fails (Q-3282).
//!
//! A reader given the writer of its own process ([`ReaderConfig::writer`]) reads no file in a refresh while that
//! writer runs and its durable position is at or below the one the reader holds, unless the lease is due; when it has
//! moved, the refresh reads the mark and the new bytes through the kept descriptors only. The manifest and the mark
//! after the pass are not checked again, nor the last batch while it lies in the mark's segment: while the writer
//! holds the store's lock only its process changes the files, and it announces each manifest record it syncs
//! ([`ReaderConfig::published`]): the manifest is read when an epoch above the one held is announced (Q-3280, Q-4511).
//!
//! The lease (`format.md` A.15, `spec.md` §7 Readers) names the lowest manifest epoch among the reader's live cuts
//! ([`LogReader::hold`]) and the epoch of the pass it is about to read, and records the highest epoch the reader has
//! read. It is written at open, and later only when either would change or half of `lease_refresh` has passed, by a
//! refresh, by [`LogReader::keep_alive`] or by [`LogReader::check_cut`]. A cut lives at most `cut_max_age` from the
//! last manifest check that found its epoch current. Renewal opens the lease by path, so a lease the writer deleted as
//! expired is created again; a lease found gone or changed since the reader wrote it ends every cut first. The lease
//! is deleted on close.
//!
//! ```
//! use std::path::Path;
//! use std::sync::Arc;
//! use std::time::Duration;
//! use kvik_log::content::Item;
//! use kvik_log::entries::Entry;
//! use kvik_log::fs::MemFs;
//! use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig};
//! use kvik_log::store::{NewStore, StoreDir};
//! use kvik_log::writer::{Log, LogWriter, SystemClock, WriterConfig};
//!
//! let fs = Arc::new(MemFs::new());
//! let new = NewStore {
//!     store_id: [1; 16],
//!     created_at: 0,
//!     site_zone: "Etc/UTC".into(),
//!     tzdata: "2026a".into(),
//!     software: "example".into(),
//! };
//! let store = StoreDir::open(fs.clone(), Path::new("store"), Some(&new)).unwrap();
//! let writer = LogWriter::open(store, WriterConfig::default(), Some([2; 16]), Duration::ZERO, 0).unwrap();
//! let log = Log::start(writer, Arc::new(SystemClock::default())).unwrap();
//! let alias = Item::from(Entry::Alias { id: 1, name: "hall".into() });
//! log.submit(vec![alias.clone()]).unwrap().wait().unwrap();
//!
//! // Another handle on the same files: no lock, no thread.
//! let clock = Arc::new(SystemClock::default());
//! let mut reader = LogReader::open(ReaderConfig::new("store", fs, clock, Some([2; 16]), [7; 16])).unwrap();
//! let update = reader.refresh().unwrap();
//! assert_eq!(update.state.durable.sequence, 1);
//! assert!(matches!(&update.events[..], [ReadEvent::Batch(b)] if b.content.items == [alias]));
//! log.shutdown().unwrap();
//! ```

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::content::BatchContent;
use crate::content_error::BodyError;
use crate::crc::crc32c;
use crate::error::FormatError;
use crate::fs::Fs;
use crate::lease::{CutEnd, Cuts, LEASE_EXPIRY, LEASE_LEN, LEASE_REFRESH, LeaseSlot, lease_name};
use crate::manifest::{LostRange, ManifestError};
use crate::mark::{MarkSlot, ResetStamp};
use crate::name::SegmentName;
use crate::published::Published;
use crate::scan::{InvalidRegion, Resume};
use crate::setaside::SetAside;
use crate::store::{LEASES_DIR, LOG_DIR, StoreError, read_descriptor};
use crate::writer::{Clock, Position, Watch};
use files::HeldSegment;
use manifest::HeldManifest;

/// How many times a reader reads the mark again when neither slot is valid (`format.md` A.10), or when it gives a
/// lower counter than one already returned (Q-4601).
pub const MARK_RETRIES: u32 = 8;
/// The longest segment file a reader reads into memory: the largest `segment_size` (1 GiB, `format.md` A.4) and
/// room for the seal blocks.
pub const MAX_SEGMENT_FILE: u64 = (1 << 30) + (32 << 20);
/// How many recently returned batches the reader keeps a checksum of, to find what a rewrite left.
const RECENT: usize = 64;

/// How a reader is opened (`api.md` `ReaderConfig`).
#[derive(Clone, Debug)]
pub struct ReaderConfig {
    /// The store directory.
    pub dir: PathBuf,
    /// The file system.
    pub fs: Arc<dyn Fs>,
    /// The clocks: monotonic for the lease's renewal, wall for its creation time.
    pub clock: Arc<dyn Clock>,
    /// The boot identity, from the same source as the mark's; `None` where the platform has none.
    pub boot_id: Option<[u8; 16]>,
    /// 16 random bytes per reader handle: the lease's name.
    pub reader_id: [u8; 16],
    /// The longest time between renewals of the lease; at most 30 minutes (`spec.md` §7 Readers): a longer value
    /// is taken as 30 minutes.
    pub lease_refresh: Duration,
    /// The restored ends in force, from the latest restore record: set-aside batches are skipped (`spec.md` §8
    /// Restore step 1).
    pub set_aside: SetAside,
    /// The longest a cut lives (`spec.md` §7 Readers); at most [`LEASE_EXPIRY`], the grace period: a longer value
    /// is taken as that, and zero as the default.
    pub cut_max_age: Duration,
    /// The writer of this process, when the reader shares it: see the module documentation (Q-3280).
    pub writer: Option<Watch>,
    /// The epoch the writer of this process announces after each manifest sync (Q-4511).
    pub published: Option<Published>,
}

impl ReaderConfig {
    /// A configuration with the default `lease_refresh` and `cut_max_age` of 30 minutes.
    pub fn new(
        dir: impl Into<PathBuf>,
        fs: Arc<dyn Fs>,
        clock: Arc<dyn Clock>,
        boot_id: Option<[u8; 16]>,
        reader_id: [u8; 16],
    ) -> Self {
        Self {
            dir: dir.into(),
            fs,
            clock,
            boot_id,
            reader_id,
            lease_refresh: LEASE_REFRESH,
            set_aside: SetAside::default(),
            cut_max_age: LEASE_REFRESH,
            writer: None,
            published: None,
        }
    }
}

/// Why a reader call failed. A failed call changes nothing the reader holds.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ReaderError {
    /// The store descriptor is missing or invalid.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Neither slot of the mark was valid after 8 more reads, or there is no mark (`format.md` A.10).
    #[error("the durable mark is unreadable")]
    MarkUnreadable,
    /// A version refusal in one file: the reader reads nothing at or past it (`format.md` A, common rules).
    #[error("{path}: {error}")]
    Unsupported {
        /// The file.
        path: PathBuf,
        /// The refusal.
        error: FormatError,
    },
    /// A complete batch whose content fails a check of the batch as a whole.
    #[error("{path} at offset {offset}: {error:?}")]
    Content {
        /// The segment.
        path: PathBuf,
        /// The batch's offset.
        offset: u64,
        /// The failure.
        error: BodyError,
    },
    /// A segment file longer than [`MAX_SEGMENT_FILE`]: not read.
    #[error("{path} is {len} bytes, longer than any segment")]
    TooLong {
        /// The segment.
        path: PathBuf,
        /// Its length.
        len: u64,
    },
    /// The manifest cannot be read.
    #[error(transparent)]
    Manifest(ManifestError),
    /// The sealed segments a new reader would read past its series directory exceed the allowance (`format.md` A.18).
    #[error(
        "series directories cover the log only through {through:?}; {bytes} sealed bytes past it"
    )]
    Uncovered {
        /// The position the directory used covers through; `None` without one.
        through: Option<Position>,
        /// The sealed bytes the reader would read.
        bytes: u64,
    },
    /// A segment the reader must read was not found, under either extension, and no recorded losses hold all of it.
    #[error("segment {file_id} is missing")]
    SegmentMissing {
        /// Its file id.
        file_id: u64,
    },
    /// More file ids below the mark have no listed segment than a reader looks for by name in one pass (Q-13159):
    /// the store is damaged, and every pass over it reports the same.
    #[error("segments {from} to {to} are not listed, more than a reader looks for by name")]
    GapTooLong {
        /// The first file id not listed.
        from: u64,
        /// The last file id of the gap that passed the limit.
        to: u64,
    },
    /// A segment the reader must read is absent and the manifest, read once more, names it released (reader cuts
    /// 3.5, RC-18): removed in order, never lost. The reader's cuts below `record` have ended.
    #[error("segment {file_id} was released")]
    Released {
        /// Its file id.
        file_id: u64,
        /// Where the released prefix ends, when its descriptions carry ranges (Q-7094).
        through: Option<Position>,
        /// The epoch of the latest residence record.
        record: u64,
    },
    /// The cut checked has ended (`spec.md` §7 Readers).
    #[error("the cut has ended: {0:?}")]
    CutEnded(CutEnd),
    /// A file operation failed.
    #[error("{path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The error.
        source: io::Error,
    },
    /// A file changed under a read that must be taken whole: read again (reader-cuts design 3.6).
    #[error("the files changed while they were read")]
    Unsettled,
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> ReaderError + '_ {
    move |source| ReaderError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// What the reader holds after a call (`api.md` `ReaderState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReaderState {
    /// The mark's position when last read: nothing above it has been returned since.
    pub durable: Position,
    /// The manifest epoch the lease names: the lowest of the live cuts' and the last pass's.
    pub epoch: u64,
    /// The mark's generation.
    pub generation: u32,
    /// The mark's reset stamp: with `durable`, the saved point a later handle can check (`spec.md` §7 Readers).
    pub stamp: ResetStamp,
    /// When the lease was last written, wall clock.
    pub lease_renewed_at: i64,
}

/// A complete batch returned by the reader.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadBatch {
    /// The segment.
    pub file_id: u64,
    /// The batch's file offset.
    pub offset: u64,
    /// Its first position.
    pub first: Position,
    /// Its last position.
    pub last: Position,
    /// Its commit time.
    pub commit_time: i64,
    /// Its content.
    pub content: BatchContent,
}

impl ReadBatch {
    /// The recovery entry this batch holds, if it is one (`spec.md` §3 Recovery rule 3).
    pub fn recovery(&self) -> Option<&crate::entries::Recovery> {
        self.content.recovery()
    }
}

/// Why the reader voided what it took.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VoidCause {
    /// A recovery entry at this position (`spec.md` §7 Readers).
    Recovery {
        /// The entry's position.
        entry: Position,
    },
    /// A batch the reader returned no longer reads the same: a start truncated it (`spec.md` §3 Recovery).
    Rewritten,
    /// The mark's generation changed (Q-118 (c)).
    Generation {
        /// The generation read so far.
        from: u32,
        /// The mark's.
        to: u32,
    },
}

/// One finding of a refresh, in log order.
#[derive(Clone, Debug, PartialEq)]
pub enum ReadEvent {
    /// A complete batch above everything taken before.
    Batch(ReadBatch),
    /// Everything taken above `above` is void; later batches may take those positions again.
    Void {
        /// The last position still valid; `Position::default()` voids everything.
        above: Position,
        /// Why.
        cause: VoidCause,
    },
    /// An invalid region below the mark: the positions between the batches around it are lost (`spec.md` §3
    /// Recovery rule 2).
    Corruption {
        /// The segment. For positions a generation before the mark's lost with its last segments, gone whole, the id
        /// after the last one before them, with an empty region.
        file_id: u64,
        /// The segment's generation, which every position lost in the region is of.
        generation: u32,
        /// The segment is of a generation before the mark's.
        earlier: bool,
        /// The region. In a segment before the mark's whose seal does not read, it runs from the last batch to the
        /// file's end.
        region: InvalidRegion,
        /// In a segment of a generation before the mark's, the last sequence it can hold that is in force: its last
        /// (from its trailer, else from what follows it in its generation) or, if lower, the restored end's (`spec.md`
        /// §8 Restore). `None` where neither is known (Q-13337). In the mark's generation, that of a region at the end
        /// of an unsealed segment before the mark's, else `None`.
        through: Option<u64>,
    },
    /// Positions between two segments that no segment present holds and no recorded loss covers (RC-8). Never those a
    /// [`ReadEvent::Corruption`] at the end of a segment reports.
    Hole {
        /// The segment after the hole.
        file_id: u64,
        /// The first position missing.
        first: Position,
        /// The last position missing.
        last: Position,
    },
}

/// The result of a refresh.
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    /// What the reader holds now.
    pub state: ReaderState,
    /// What it found since the last refresh.
    pub events: Vec<ReadEvent>,
    /// The mark had another reset stamp, or had moved backwards, after the pass: it was discarded and nothing changed
    /// (`spec.md` §7 Readers).
    pub discarded: bool,
}

/// A cut of the log (Q-850, Q-903): the manifest epoch whose files it reads, the durable position and the reset
/// stamp it was read under. Its lease protects it until it is released, expires or ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Cut {
    /// Its id in this reader.
    pub id: u64,
    /// The manifest epoch.
    pub epoch: u64,
    /// The durable position.
    pub durable: Position,
    /// The reset stamp.
    pub stamp: ResetStamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fingerprint {
    file_id: u64,
    /// The segment's name when the batch was read.
    segment: SegmentName,
    /// The batch's offset and end.
    offset: u64,
    end: u64,
    /// CRC32C over the batch's bytes, commit block included; computed when the pass that returned it ends, for the
    /// [`RECENT`] batches still remembered then.
    crc: Option<u32>,
    first: Position,
    last: Position,
}

/// Where reading continues, what was taken, and what is remembered to check it.
#[derive(Clone, Debug, Default)]
struct View {
    generation: Option<u32>,
    /// The segment being read (0 before the first), its name's generation, and the point in it; `None` from its
    /// start.
    file_id: u64,
    segment_generation: u32,
    resume: Option<Resume>,
    taken: Position,
    recent: VecDeque<Fingerprint>,
    /// Regions returned, by file and byte span: one met again with a new extent is returned again (Q-200).
    regions: BTreeSet<(u64, u64, u64)>,
    /// The last region that ran to a mark.
    to_mark: Option<lost_tail::ToMark>,
    /// Batches whose last position is at or below this are passed over, their recovery entries included: what a
    /// series directory already holds ([`LogReader::start_after`]).
    floor: Position,
    /// A pass reached its mark or `upto`: what is released above what was taken was written later (Q-13341).
    caught_up: bool,
}

/// The bytes of the segment followed up to the mark, kept between refreshes so that a refresh reads and zeroes only
/// what is new; empty after a whole-file read and when another segment is followed.
#[derive(Default)]
struct Scratch {
    file_id: Option<u64>,
    bytes: Vec<u8>,
    /// The bytes are the whole of this earlier segment, kept because a bounded refresh stopped inside it.
    whole: Option<u64>,
}

impl std::fmt::Debug for Scratch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Scratch({:?}, {} bytes)", self.file_id, self.bytes.len())
    }
}

/// A reader of the log. See the module documentation.
#[derive(Debug)]
pub struct LogReader {
    cfg: ReaderConfig,
    store_id: [u8; 16],
    log_dir: PathBuf,
    lease_path: PathBuf,
    lease: LeaseSlot,
    /// The lease file as last written.
    image: Option<[u8; LEASE_LEN]>,
    renewed_at: Duration,
    cuts: Cuts,
    /// The last manifest check.
    checked_at: Duration,
    manifest: HeldManifest,
    state: ReaderState,
    view: View,
    /// The segment [`LogReader::start_past`] passed over, with every one before it; lookups pass over them too.
    past: Option<(u32, u64)>,
    lost: Vec<LostRange>,
    scratch: Scratch,
    /// The manifest's lost ranges changed since [`LogReader::lost_ranges`] last took them.
    lost_stale: bool,
    /// What [`LogReader::lookup`] keeps of sealed segments' indexes and of segments' batches.
    caches: lookup::Caches,
    gone: segments::Gone,
    /// [`segments::MAX_PROBES`]; lower in tests.
    probe_limit: u64,
    verified: continuity::Verified,
    /// Per generation, the last sequence the caller serves from elsewhere ([`LogReader::serve_through`]).
    served: std::collections::BTreeMap<u32, u64>,
    closed: bool,
    /// The update counter of the mark the last refresh read, under `state.stamp`; 0 when that refresh left some unread.
    mark_counter: u64,
    mark_file: std::sync::Mutex<Option<Box<dyn crate::fs::FsFile>>>,
    /// The counter of the last mark a read returned; see `files.rs` `not_older`.
    mark_seen: std::sync::atomic::AtomicU64,
    /// The followed segment's descriptor, kept between refreshes.
    segment: Option<HeldSegment>,
    /// The last refresh read up to its mark: no budget or `upto` stopped it, and it was not discarded.
    complete: bool,
}

impl LogReader {
    /// Opens a reader on the store in `cfg.dir`: reads the descriptor without the lock, reads the mark and the
    /// manifest, and writes the lease naming the manifest's epoch. Reads no segment: the first
    /// [`LogReader::refresh`] returns the log from its start.
    ///
    /// Checks no sealed segment's name: each is checked at its first use, and a misnamed one fails that call with
    /// [`StoreError::SegmentMisnamed`] (`format.md` A.12). A caller that wants every name checked before it starts runs
    /// [`crate::sealed_check::check_store`] first; kvik's `Reader::open` runs [`crate::sealed_check::check_near`], for
    /// those nearest the mark.
    pub fn open(mut cfg: ReaderConfig) -> Result<Self, ReaderError> {
        cfg.lease_refresh = cfg.lease_refresh.min(LEASE_REFRESH);
        if cfg.cut_max_age.is_zero() {
            cfg.cut_max_age = LEASE_REFRESH;
        }
        cfg.cut_max_age = cfg.cut_max_age.min(LEASE_EXPIRY);
        let store_id = read_descriptor(&*cfg.fs, &cfg.dir)?.store_id;
        let log_dir = cfg.dir.join(LOG_DIR);
        let lease_path = cfg.dir.join(LEASES_DIR).join(lease_name(&cfg.reader_id));
        let now = cfg.clock.monotonic();
        let wall = cfg.clock.wall();
        let lease = LeaseSlot {
            epoch: 0,
            refresh_counter: 0,
            boot_id: cfg.boot_id.unwrap_or_default(),
            created_at: wall,
            highest_read: 0,
        };
        let mut r = Self {
            store_id,
            log_dir,
            lease_path,
            lease,
            image: None,
            renewed_at: now,
            cuts: Cuts::default(),
            checked_at: now,
            manifest: HeldManifest::default(),
            state: ReaderState {
                durable: Position::default(),
                epoch: 0,
                generation: 0,
                stamp: ResetStamp::default(),
                lease_renewed_at: wall,
            },
            view: View::default(),
            past: None,
            lost: Vec::new(),
            scratch: Scratch::default(),
            lost_stale: false,
            caches: lookup::Caches::default(),
            gone: segments::Gone::default(),
            probe_limit: segments::MAX_PROBES,
            verified: continuity::Verified::default(),
            served: std::collections::BTreeMap::new(),
            closed: false,
            mark_counter: 0,
            mark_file: std::sync::Mutex::default(),
            mark_seen: std::sync::atomic::AtomicU64::new(0),
            segment: None,
            complete: false,
            cfg,
        };
        let mark = r.read_mark()?;
        r.take_manifest()?;
        r.renew(r.manifest.epoch, mark.generation)?;
        r.lost = r.manifest.lost.clone();
        r.lost_stale = false;
        r.state.durable = Position {
            generation: mark.generation,
            sequence: mark.last_sequence,
        };
        r.state.generation = mark.generation;
        r.state.stamp = mark.stamp;
        Ok(r)
    }

    /// What the reader holds.
    pub fn state(&self) -> ReaderState {
        self.state
    }

    /// The lost ranges the manifest held at the last refresh or due renewal (`api.md`: a reader's health reports
    /// what the files hold).
    pub fn lost_ranges(&self) -> &[LostRange] {
        &self.lost
    }

    /// Bytes kept between refreshes: those of the segment followed, up to the mark (module documentation).
    pub fn kept_bytes(&self) -> usize {
        self.scratch.bytes.capacity()
    }

    /// Frees the bytes kept between refreshes, for a reader that will look facts up rather than refresh; a later
    /// refresh reads its segment again from the point reached.
    pub fn release_bytes(&mut self) {
        self.scratch = Scratch::default();
    }

    /// The lease file's path.
    pub fn lease_path(&self) -> &Path {
        &self.lease_path
    }

    /// The `lease_refresh` and `cut_max_age` in force, bounded as [`LogReader::open`] bounds them.
    pub fn ages(&self) -> (Duration, Duration) {
        (self.cfg.lease_refresh, self.cfg.cut_max_age)
    }

    /// Re-reads the mark, the manifest and the batches appended since the last refresh, below the mark only, and
    /// renews the lease when due (module documentation; `api.md` `refresh`). On an error nothing the reader
    /// holds changes and nothing it found is lost: the next refresh finds it again.
    pub fn refresh(&mut self) -> Result<Update, ReaderError> {
        self.refresh_inner(None, None).map(|(u, _)| u)
    }

    /// [`LogReader::refresh`] that stops after the batch that brings the items it returns to `max_items` or more,
    /// so that a reader taking a long log holds one part of it at a time. Returns whether more may follow; until a
    /// call returns `false`, [`ReaderState::durable`] is the last position returned rather than the mark's.
    pub fn refresh_some(&mut self, max_items: usize) -> Result<(Update, bool), ReaderError> {
        self.refresh_inner(Some(max_items.max(1)), None)
    }

    /// [`LogReader::refresh_some`] that returns no batch above `upto`, as if the mark stood there: a second reader
    /// brought to another reader's cut. [`ReaderState::durable`] is the mark's position once it returns `false`.
    pub fn refresh_upto(
        &mut self,
        max_items: usize,
        upto: Position,
    ) -> Result<(Update, bool), ReaderError> {
        self.refresh_inner(Some(max_items.max(1)), Some(upto))
    }

    /// Drops the kept mark and segment descriptors, so that the next refresh opens every file by path: the oracle of
    /// the differential tests (Q-3282).
    #[doc(hidden)]
    pub fn drop_descriptors(&mut self) {
        self.segment = None;
        *self.mark_file.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Whether the mark changed since the last refresh read it, reading the mark alone: a refresh that finds it
    /// unchanged reads no new batch. A power loss can take the counter back, so a mark under another reset stamp has
    /// moved whatever its counter (Q-12961). The manifest is not read, so a change to it alone is not seen.
    pub fn mark_moved(&self) -> Result<bool, ReaderError> {
        let mark = self.read_mark_held()?;
        Ok(mark.counter != self.mark_counter || mark.stamp != self.state.stamp)
    }

    /// Before the first refresh: starts the reader in the segment of the mark's generation that holds the position
    /// after `after` (the newest whose header's `base_sequence` is at most one above it: the mark's segment and the two
    /// before it by name, then a binary search over headers; no listing, query design 9.0b1), and passes over every batch at or below `after`, so that a reader continuing a series directory
    /// (`format.md` A.18) reads only what the file does not cover. Returns whether it found that segment; if not, or
    /// after a refresh, nothing changes and the reader reads from the log's start.
    pub fn start_after(&mut self, after: Position) -> Result<bool, ReaderError> {
        if self.view.generation.is_some() || self.view.taken != Position::default() {
            return Ok(false);
        }
        let mark = self.read_mark()?;
        let marked = Position {
            generation: mark.generation,
            sequence: mark.last_sequence,
        };
        if after.generation != mark.generation || after > marked || mark.file_id == 0 {
            return Ok(false);
        }
        let next = after.sequence.saturating_add(1);
        let mut probed = lookup_at::Probed::default();
        let mut holding = None;
        for k in (mark.file_id.saturating_sub(2).max(1)..=mark.file_id).rev() {
            match self.base_of(mark.generation, k, mark.file_id, &mut probed.bases) {
                Ok(Some(b)) if b <= next => {
                    holding = Some(k);
                    break;
                }
                Ok(_) => {}
                // The full search decides whether this file might hold `next` (Q-10841).
                Err(_) => break,
            }
        }
        if holding.is_none() {
            holding = self.segment_holding(next, mark.generation, mark.file_id, &mut probed)?;
        }
        if let Some(file_id) = holding {
            self.view = View {
                generation: Some(mark.generation),
                file_id,
                segment_generation: mark.generation,
                taken: after,
                floor: after,
                ..View::default()
            };
            return Ok(true);
        }
        Ok(false)
    }

    /// Before the first refresh: starts the reader at the segment after sealed segment `file_id` of `generation`,
    /// passing over it and every segment before it, as over a torn prefix (an unreadable segment, Q-7645), for its
    /// lookups too (Q-11700); returns the last position passed over. `None`, changing nothing, when that is not the
    /// mark's generation, there is no later segment, one the manifest lists is absent before it (an id never used is
    /// none) or its header cannot be read.
    pub fn start_past(
        &mut self,
        generation: u32,
        file_id: u64,
    ) -> Result<Option<Position>, ReaderError> {
        if self.view.generation.is_some() || self.view.taken != Position::default() {
            return Ok(None);
        }
        let mark = self.read_mark()?;
        if generation != mark.generation || file_id >= mark.file_id {
            return Ok(None);
        }
        let Some((found, f)) = self.next_present(file_id, &mark)? else {
            return Ok(None);
        };
        let next = found.file_id;
        if next > file_id + 1 {
            let (bytes, m) = self.manifest_now()?;
            let listed = crate::manifest::listed_segments(&bytes, &m);
            let absent = (generation, file_id + 1)..(generation, next);
            if listed.range(absent).next().is_some() {
                return Ok(None);
            }
        }
        // An invalid header answers `None` here, as documented, not the search's error (Q-10842).
        let Some(base) = self.segment_base(found, &*f)? else {
            return Ok(None);
        };
        let after = Position {
            generation: mark.generation,
            sequence: base - 1,
        };
        self.view = View {
            generation: Some(mark.generation),
            file_id: next,
            segment_generation: mark.generation,
            taken: after,
            floor: after,
            ..View::default()
        };
        self.past = Some((generation, file_id));
        self.caches.drop_slots();
        Ok(Some(after))
    }

    /// Reads the mark and the manifest again before the first refresh, so that what a caller judges against
    /// [`LogReader::state`] and [`LogReader::lost_ranges`] before it starts (a series directory to start after,
    /// `format.md` A.18) is judged against the files as they are now. `false`, reading nothing, once a refresh or a
    /// start has run.
    pub fn reread(&mut self) -> Result<bool, ReaderError> {
        if self.view.generation.is_some() || self.view.taken != Position::default() {
            return Ok(false);
        }
        let mark = self.read_mark()?;
        self.take_manifest()?;
        if self.renewal_due(self.manifest.epoch) {
            self.renew(self.manifest.epoch, mark.generation)?;
        }
        self.lost = self.manifest.lost.clone();
        self.lost_stale = false;
        self.state.durable = Position {
            generation: mark.generation,
            sequence: mark.last_sequence,
        };
        self.state.generation = mark.generation;
        self.state.stamp = mark.stamp;
        Ok(true)
    }

    /// Positions at or below `through`'s sequence for their generation, which the caller serves from elsewhere (the
    /// compacted files, C(g)): a hole between segments wholly among them leaves lookups complete (Q-11662).
    pub fn serve_through(&mut self, through: &std::collections::BTreeMap<u32, u64>) {
        self.served.clone_from(through);
    }

    /// Drops the position (the view and the followed segment) so that the next pass reads as a new reader would,
    /// keeping the lease and its cuts (reader-cuts design 3.6, RC-10).
    pub fn restart(&mut self) {
        self.view = View::default();
        self.segment = None;
        self.scratch = Scratch::default();
        self.complete = false;
        self.mark_counter = 0;
    }

    /// Whether the mark still has `st`'s generation and reset stamp and is not behind its durable position: what
    /// was read against `st` still holds (reader-cuts design 3.6).
    pub fn mark_holds(&self, st: &ReaderState) -> Result<bool, ReaderError> {
        let mark = self.read_mark()?;
        let at = Position {
            generation: mark.generation,
            sequence: mark.last_sequence,
        };
        Ok(mark.generation == st.generation && mark.stamp == st.stamp && at >= st.durable)
    }

    /// The writer of this process while it runs.
    fn local(&self) -> Option<&Watch> {
        self.cfg.writer.as_ref().filter(|w| !w.stopped())
    }

    fn refresh_inner(
        &mut self,
        budget: Option<usize>,
        upto: Option<Position>,
    ) -> Result<(Update, bool), ReaderError> {
        let local = self.local().map(Watch::durable);
        let due = self.renewal_due(self.manifest.epoch);
        // Invariant W-3: the writer publishes its durable position after the mark names it and before it acknowledges
        // (C-2), so nothing acknowledged lies above what this reader read up to.
        if self.complete
            && !due
            && !self.announced()
            && local.is_some_and(|d| d <= self.state.durable)
        {
            self.manifest_current();
            return Ok((
                Update {
                    state: self.state,
                    events: Vec::new(),
                    discarded: false,
                },
                false,
            ));
        }
        self.complete = false;
        // A mark removed and created again by a start is followed at once; the writer of this process keeps its own.
        let mark = if local.is_none() && (due || self.mark_unlinked()) {
            self.segment = None;
            self.read_mark()?
        } else {
            self.read_mark_held()?
        };
        // Only the mark's segment is read through a kept descriptor: an earlier one is opened by name again, so one
        // removed is found missing as before (Q-951). A start deletes a segment only once no batch in it is in use, so
        // the mark then names another, and file ids are never reused (Q-3282).
        if self
            .segment
            .as_ref()
            .is_some_and(|h| h.name.file_id != mark.file_id)
        {
            self.segment = None;
        }
        let renewed = self.renew_view(local.is_some(), mark.generation)?;
        let mut view = self.view.clone();
        let mut events = Vec::new();
        let mut scratch = std::mem::take(&mut self.scratch);
        let mut held = self.segment.take();
        let read = self.read_log(
            &mut view,
            &mark,
            &mut events,
            (&mut scratch, &mut held),
            (budget, upto, local.is_some()),
        );
        if scratch.file_id.is_none() && scratch.whole.is_none() {
            scratch.bytes = Vec::new();
        }
        self.scratch = scratch;
        // The lease was written whatever the log held: keep its state.
        if let Some(r) = renewed {
            self.commit_lease(r);
        }
        let end = match read {
            Err(ReaderError::SegmentMissing { file_id }) => {
                return Err(self.missing_or_released(file_id, mark.generation));
            }
            r => r?,
        };
        let more = end == pass::End::Budget;
        let took = !events.is_empty()
            || (view.file_id, view.resume, view.taken)
                != (self.view.file_id, self.view.resume, self.view.taken);
        // A mark with another reset stamp, or one that moved backwards, while the files were read: a start may have
        // rewritten what was read under the first one. Discard the pass; the next refresh checks what it holds and
        // reads again. A pass that took nothing has nothing to discard.
        if took
            && local.is_none()
            && let Ok(again) = self.read_mark_held()
            && behind(&again, &mark)
        {
            if self.scratch.whole.take().is_some() {
                self.scratch.bytes = Vec::new();
            }
            // Nothing was taken: more may follow, so a caller reading in parts reads again.
            return Ok((
                Update {
                    state: self.state,
                    events: Vec::new(),
                    discarded: true,
                },
                true,
            ));
        }
        self.segment = held;
        self.complete = end == pass::End::Mark;
        self.view = view;
        self.view.caught_up |= !more;
        // A refresh that stopped short of the mark has not read all it shows.
        self.mark_counter = if more { 0 } else { mark.counter };
        if self.lost_stale {
            self.lost = self.manifest.lost.clone();
            self.lost_stale = false;
        }
        self.state.durable = if more {
            self.view.taken
        } else {
            Position {
                generation: mark.generation,
                sequence: mark.last_sequence,
            }
        };
        self.state.generation = mark.generation;
        self.state.stamp = mark.stamp;
        Ok((
            Update {
                state: self.state,
                events,
                discarded: false,
            },
            more,
        ))
    }

    /// Closes the reader and deletes its lease.
    pub fn close(mut self) -> Result<(), ReaderError> {
        self.closed = true;
        match self.cfg.fs.remove_file(&self.lease_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_err(&self.lease_path)(e)),
        }
    }
}

impl Drop for LogReader {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.cfg.fs.remove_file(&self.lease_path);
        }
    }
}

/// Computes the checksum of the remembered batches that have none, all of them read from `bytes` in this pass.
/// A batch cut inside its padding is whole and ends past `bytes`.
fn fingerprint(recent: &mut VecDeque<Fingerprint>, bytes: &[u8]) {
    for fp in recent.iter_mut().rev().take_while(|fp| fp.crc.is_none()) {
        fp.crc = Some(crc32c(
            &bytes[fp.offset as usize..bytes.len().min(fp.end as usize)],
        ));
    }
}

/// Whether mark `b` is not a later state of mark `a`: another generation or reset stamp, a lower last position, or
/// an earlier place.
fn behind(b: &MarkSlot, a: &MarkSlot) -> bool {
    b.generation != a.generation
        || b.stamp != a.stamp
        || b.last_sequence < a.last_sequence
        || (b.file_id, b.offset) < (a.file_id, a.offset)
}

mod commits;
mod continuity;
mod files;
mod lease;
mod lookup;
mod lookup_at;
mod lost;
mod lost_tail;
mod manifest;
mod missing_end;
mod named;
mod pass;
mod released;
mod segments;
mod spans;
mod start_at;
#[cfg(test)]
mod tests;

pub use commits::CommitFind;
pub use lookup::{
    FoundFact, LOOKUP_CACHE_BYTES, Lookup, PIECE, Planned, Ran, TAIL, Wanted, Within,
};
pub use lookup_at::WantedAt;
pub use manifest::{ManifestWitness, manifest_moved};
pub(crate) use segments::MAX_PROBES;
