# kvik interface, v1 outline (partly implemented)

The shape of the public Rust interface. The `kvik` crate implements most of it (see its README for what still returns `NotSupportedYet`); sections for later roadmap items are still proposals; the rules they must obey are in [`spec.md`](spec.md). Code blocks are
illustrative and are not compiled. Sections marked as accepted at gate 3.3 are what roadmap section 4 builds;
the rest is filled in by the roadmap items named.

## Principles
- **One writer handle per store directory;** any number of read-only handles, in the same or another process.
- **No threads the caller cannot see or stop:** the engine's threads are the ones listed under Threads, started at
  open and joined at shutdown. The interface is runtime-neutral: the engine uses no async runtime and exposes none.
  Shutdown is explicit and waits for a final sync.
- **Nothing blocks the writer.** Consumer code, queries and compaction never run on the commit path.
- **Errors are typed.** A refusal (per reading: invalid value, retired series) is distinct from waiting
  (back-pressure) and from a fault (failed write or sync); a fault makes the store read-only.
- **Everything the engine depends on from outside is a trait** with a production and a test implementation:
  clock, file system, backup sink, boot identity, tzdata, entropy.
- **Stable shapes.** Every public enum and every configuration or result struct is `#[non_exhaustive]`; structs a
  caller builds have `Default` or a constructor with setters; no third-party type (runtime, time library, `bytes`)
  appears in a signature, only std types. Conversions to a time library's types sit behind an optional feature.

## What 1.0 promises
- From 1.0 the `kvik` crate's public items keep their names and meaning until the next major version. Items marked
  `#[doc(hidden)]` and features whose name starts with `unstable` are outside the promise (Q-13270): the first are
  what a store written by a later version can hold, the second hooks for kvik's own tests and features not finished.
- The feature `jiff` means jiff 0.2; a later major version of jiff gets a feature of its own (Q-13271).
- Five crates are outside the promise and stay at 0.1: `kvik-sql` and `kvik-export`, whose signatures carry types of
  datafusion, arrow and parquet, and `kvik-backup`, `kvik-files` and `kvik-log`, which are internal to `kvik`;
  the types `kvik` re-exports from them, such as `env::Fs`, are part of its promise.

## Threads (accepted at gate 3.3)
- Futures returned by the interface are runtime-neutral: the engine's threads complete them, and they can be
  awaited on any executor or blocked on. A waker given to one must only schedule its task: one that polls the task in
  place and calls the store from there can wait for ever. This holds for `emit` and for a consumer's calls alike.
- The engine owns these named threads, started by `Store::open` and joined by `shutdown`; there are no others:
  `kvik-writer` (validate, batch, write, sync, mark update and mark timer, free-space check), `kvik-maint` (segment
  creation ahead of use, sealing; later compaction, tiering, checkpoints and uploads), `kvik-deliver` (from roadmap
  5.2: routing, funnel timers, those an emit found due among them, the cursor writes due once a second, one
  consumer at a time, and waking the consumers that wait at a fault or to read the log again), and `kvik-scan` while a
  seeded start scans the log below its seed (Q-1115). A `Reader` owns no query thread: the first live session of the
  writer's process starts `kvik-fanout` (Q-1118), which ends when the writer stops or the reader is dropped, and a
  reader whose streams hold query slots runs `kvik-slots` while they do (Q-10133, Q-10223). A sink (`kvik-sink`) owns
  its upload workers, `kvik-sink-<n>`.
- With `log.commit_on_caller` on, `emit` may run the batch write and sync on the calling thread before it returns
  (spec §3 Threads, Q-3207): the call blocks that thread for a sync, and for as long as the device stalls; on a
  single-threaded async executor, other tasks wait meanwhile. Off (the default), `kvik-writer` commits every batch.
- `Store` calls that wait are `async`; `Reader` calls are blocking file I/O (Reader processes, Reading). The model
  backend may implement the same interface with no threads.

## Opening
```rust
let store = Store::open(
    StoreConfig::new(path, tz)        // tz: the site zone at creation; checked at every later open
        .create_if_missing(true)       // creates only in a missing or empty directory (format.md A.12)
        .log(LogConfig::default())     // segment size, seal interval, sync interval bounds, batch size, mark sync
        .limits(Limits::default())     // queue sizes, series ceiling, disk marks
        .tiers(TierConfig::default())  // not used in this version; a cold path is refused (Configuration)
        .env(Env::system()),           // clock, file system, boot identity, tzdata, entropy
).await?;
let reader = Reader::open(ReaderConfig::new(path))?;   // read-only; no lock; may be another process; blocking
store.shutdown().await?;                               // final sync, checkpoint if small, release the lock
```
`Store::open` runs recovery and returns only when the log is consistent. It fails if another writer holds the
directory, also in the same process (`OpenError::Locked`), if a sealed segment or
the manifest is another store's (`Misnamed`, `Corrupt`), or if a file has a newer major format version or an unknown critical element. It also resumes a directory part-way through a restore
(roadmap 8.3). A checksum-valid batch in an unsealed segment whose content does not decode does not refuse the start: it
is handled as any other damage there (spec §3 Recovery rules 1 to 3), so below the durable mark its positions are a
recorded loss (`data_lost`).

`time_zone` is the site zone at creation; at every later open it must equal the zone in force after resolving links,
else `OpenError::SiteZoneMismatch`. The zone is changed by `store.set_site_zone(zone, effective_from).await` (a
site-zone entry, spec §5.7), and then in the configuration.

**tzdata** (spec §5.7). The writer reads the host's release through `Env::tz` at open only in this version, so a new
release takes effect at the next open (Q-13031). If it is not the version in force the open writes a tzdata entry
naming its own, before it accepts ingest, and rebuilds the affected calendar days. No open is
refused for a tzdata release: a reader, or a restore drill, computes calendar results with its own release from the
UTC data, using a stored calendar node only where the node's recorded version is its own release. A writer that
cannot write, and values other than calendar results in a reader of another release, are open (Q-93 in
`model/OPEN-QUESTIONS.md`).

## Configuration (accepted at gate 3.3)
The keys roadmap section 4 needs; all may change between opens.

| Key | Type | Default | Limits |
|---|---|---|---|
| `log.segment_size` | `u64` bytes | 64 MiB | 16 MiB – 1 GiB, a multiple of 4,096; applies to new segments, the longest one is created at (shorter at a low load, Q-3523). A new store creates two at this size, so it takes about 129 MiB at the default. A crafted or damaged file's cost to a start is promised as measured at the default (Q-970), so above it `attach_backup` first logs a warning through `tracing`, for a bucket others may be able to write |
| `log.seal_interval` | `Duration` | 5 min | > 0, below 292 years |
| `log.min_sync_interval` | `Duration` | 10 ms | spec §3 Group commit: the ceiling of the batch-sync interval, and the interval before the first sample; 0 disables the sync budget, so batch syncs run back to back. Mark syncs, timed or forced, spend nothing of the budget |
| `log.sync_interval_floor` | `Duration` | 2 ms | spec §3 Group commit: the least batch-sync interval. Any window holds at most its length over the least interval, plus eight, batch syncs, so at most 1/floor a second over time: 500 at the default, about 165 GiB of host writes a day at 4 KiB a sync if sustained; a deployment on flash that is sensitive to wear sets a longer floor, with `min_sync_interval` at least as long. At or above `min_sync_interval` the interval is fixed at it (Q-710, Q-981, Q-985) |
| `log.max_batch_bytes` | `u64` | 1 MiB | 64 KiB – 8 MiB |
| `log.mark_sync` | `MarkSync::Interval(Duration)` or `MarkSync::EveryCommit` | `Interval(1 s)` | d > 0, below 292 years. `Interval(d)` is spec §3's `mark_sync_interval` (`format.md` A.10), the same key; forced to `EveryCommit` without a boot identity; `EveryCommit` avoids the remount limit of spec §3 Recovery rule 1. Batches holding an entry that is not a fact, and the first batch in each segment when it is unflagged (Q-630), force a mark sync at once either way |
| `log.commit_on_caller` | `bool` | `false` | Commit a reading call on its caller's thread when no other commit runs (spec §3 Threads, Threads above, Q-3207) |
| `log.release_after` | `Option<Duration>` | 7 days | Release is on by default but runs only with `compaction.enabled`; a store without compaction keeps every segment, and so does `None` (spec §7 Release, Q-7061, Q-4253) |
| `log.max_unsynced` | `Duration` | 1 s | Comes later; no such key yet. > 0 and at most the `mark_sync` interval: the latest the writer starts the sync after the first flagged batch (a batch of series at `Durability::Written`) written since the last sync (spec §3 Commit). A power loss or a kernel crash removes at most the readings acknowledged since the last log sync that returned, so a slow device widens that window (Q-681) |
| `limits.ingest_queue` | `usize` readings | 65,536 | ≥ 1,024; a call is at most `min(65,536, ingest_queue)` readings |
| `limits.ingest_queue_bytes` | `u64` bytes | 64 MiB | ≥ 8 MiB. The data blocks of queued calls, each encoded alone; a call that would pass it waits as for a full queue (`Wait::QueueFull`), and a call into an empty queue is always taken (Q-115 (n)) |
| `limits.series_ceiling` | `u32` | 100,000 | any |
| `limits.label_versions_per_series` | `u64` | 1,024 | Comes later; no such key yet. spec §2.1 Labels; checked at a label call only, on the versions it adds (Q-1024); a start applies every kept version whatever the limit |
| `limits.label_versions` | `u64` | 1,000,000 (`LABEL_VERSIONS_DESKTOP`) | Comes later; no such key yet. spec §2.1 Labels, as above; 100,000 (`LABEL_VERSIONS_MINIMAL`) suits the minimal class. Each process that reads labels holds about 48 bytes a version (Q-880) |
| `limits.label_bytes` | `u64` bytes | 32 MiB (`LABEL_BYTES_DESKTOP`) | Comes later; no such key yet. spec §2.1 Labels, as above, each label change at its encoded length (Q-1022); 4 MiB (`LABEL_BYTES_MINIMAL`) suits the minimal class |
| `limits.disk_low` | fraction and bytes | 5 %, 2 GiB | the fraction from 0 to below 1, judged in whole per cent, so 0.995 and above is all of the disk and below 0.005 none; any bytes. The larger applies; bytes alone where the file system's size is unknown; compaction pauses below it only while `log.release_after` is unset |
| `limits.disk_critical` | `u64` bytes | 512 MiB | any; a mark no disk reaches makes every write wait (`Wait::DiskFull`) |
| `limits.future_tolerance`, `limits.default_lateness_bound` | `Duration` | 60 s, 5 min | both below 292 years, the lateness bound > 0 |
| `limits.consumer_queue` | `usize` deliveries | 4,096 | ≥ 1. Deliveries a consumer's queue holds before it catches up from the log (spec §4 Overflow, with the exception for gate transitions), and the most handed out and not confirmed: a consumer that does not confirm at least once every `consumer_queue` deliveries is given nothing more (Consuming) |
| `limits.window_memory` | `u64` bytes | 512 MiB (`WINDOW_MEMORY_DESKTOP`) | ≥ 4 KiB. The recent windows' bytes in all (spec §5.1, Q-751): half for the writer's decision windows and revised-key index, half for the deliverer's windows. Within it each series holds 15 minutes of facts, at most 1,024, and beyond it the oldest keys are read from the log instead (spec §2.4, slow path); decisions do not change. 64 MiB (`WINDOW_MEMORY_MINIMAL`) suits the minimal class. See Memory below |
| `limits.delivery_memory` | `u64` bytes | 64 MiB (`DELIVERY_MEMORY_DEFAULT`) | ≥ 64 KiB. The deliverer's records of the kept log for consumers behind live, counted at 224 bytes a record (Q-12516): taken records past it leave oldest first, and a consumer that needs them reads them from the log again, a part of the bound at a time; delivery order and once-only delivery are unchanged. |
| `limits.max_consumers` | `usize` | 64 | At most 65,536. Consumers a store can have |
| `conditions.replay_max` | `ReplayMax { span: Duration, facts: u64 }` | 24 h, 1,000,000 | span > 0, below 292 years; any count. spec §6 Gates, Resume: a resume replays gate transitions only while the commit clock is within `span` of the consumer's checkpoint and at most `facts` facts follow it; beyond it the gates are rebuilt from history and the resume counted (`transitions_not_replayed`). Durable backend only (Q-2085) |
| `conditions.checkpoint_interval` | `Duration` | 60 s | > 0, below 292 years. The longest a consumer's gate checkpoint lags its engine while the engine moves and nothing else writes one (Q-1395, Q-2086) |
| `tree.enabled` | `bool` | on | Builds and checkpoints the summary tree that serves charts over old data. Off, the writer marks nothing on the commit path and writes nothing under `tree/`; a reader still uses a tree an earlier run left while the log since its checkpoint is short (at most 2^20 positions and 64 sealed segments, Q-13735), and takes facts otherwise. At any start with the tree on, not only when it is turned back on, a tree behind by more than the reader's stretch limit (2^20 positions) is discarded and rebuilt in the background, as after a loss (Q-2755); with it off nothing is discarded. Durable backend only |
| `compaction.enabled` | `bool` | off | Compacts listed sealed segments into chunk files on the maintenance thread (spec §7). Readers serve positions the manifest lists as compacted from chunk files; sealed segments it has compacted are removed after `log.release_after` (7 days by default; spec §7 Release, Q-3575). Durable backend only |
| `compaction.run_bytes` | `u64` bytes | 64 MiB | ≥ 1. A run takes listed segments until their bytes reach this. A run waits while free space less a quarter of its input would fall to `limits.disk_critical` plus one `log.segment_size` (`OutOfSpace`); with `log.release_after` unset, or while a backup holds release (`BackupDetached`, `UploadStalled`), it also waits while free space is below the low mark (`limits.disk_low`, Q-8160, Q-11541). On macOS and Windows there is no cache drop, so compaction on releases nothing there and no longer pauses at the low mark (Q-9591) |
| `maintenance.cpu_share` | `Option<f64>` | 0.25 of a core, 0.15 on one core | above 0, at most 1. The fraction of one core the maintenance task may work |
| `maintenance.io_rate` | `u64` bytes a second | 8 MiB/s | ≥ 128 KiB/s. Bytes the maintenance task may read and write a second |
| `query_slots` | `Option<u32>` | 4 | 1 to 1,024. The query slot files the writer keeps under `leases/` (Reading, Admission): how many heavy reads run at once across the store's reader processes |
| `maintenance.memory` | `u64` bytes | 32 MiB | ≥ 8 MiB. Bytes a run may hold |
| `scrub.period` | `Option<Duration>` | 30 days | ≥ 1 day, below 292 years; `None` turns it off. Every live local segment and compacted file is read from the device once a period, spread evenly by bytes, on the maintenance thread within its share, with compaction on or off. Only files the manifest lists are checked, and sealed segments are listed only with `compaction.enabled` (Q-10388): `ScrubStats.unlisted` counts the ones no pass reads; a file is marked only when two full reads, the second after a fresh cache drop, both differ from its recorded hash (spec §8 Hashes, Q-10251, Q-10256). With a backup attached the bucket is checked on the same schedule (The check of the bucket, below); `None` turns that off too. Durable backend only |
| `backup.stall_after` | `Duration` | 1 hour | any. Uploads failing for this long, or one step of the uploads or of the check of the bucket that has run for this long without an answer, report `Reason::BackupStalled` (Q-13167); a failure no retry mends (another object under a key, a local file that fails its hash, an object too large, a marker of a later version, a record in the bucket that does not open, which the error names: Q-13168) reports it at once (Q-10245). Durable backend only |
| `backup.sample_download` | `bool` | on | Whether each check of the bucket downloads and verifies one object (Q-12785). Off, the check still lists and looks up, and nothing proves that an object's content is whole. Durable backend only |
| `tiers.cold`, `tiers.eviction_age`, `tiers.fill_threshold` | `Option<PathBuf>`, `Duration`, `f64` | `None`, 90 days, 0.7 | Not used yet, leave unset |

A value outside its limits is `OpenError::Config { key, reason }`, alike on both backends. "Below 292 years" is at most
`i64::MAX` ns; `limits.max_consumers` is at most 65,536 (Q-13445). A key whose row gives no limit
takes any value.

`stats().maintenance.awaiting_release` is `Option<String>`, `None` when nothing waits: why the lowest compacted segment
still local waits, as the release check named it. `LossOpen(identity)`: an unacknowledged log-scoped loss meets the
segment, ended by its closing record (under `repair.acknowledge = Automatic` written once its re-send stage ends, a day
after it was recorded by default; under `Manual` by `acknowledge_losses`) or `acknowledge_corruptions` for its
corruption, and then the hold, also for a loss a compacted copy serves, which `losses()` leaves out (Q-9540, Q-9592,
Q-11331). On a store with a backup, `BackupDetached` (nothing attached in this run) and `UploadStalled` also keep
retired compacted files; `Stray`: a file under a released segment's name that is not that segment cannot be moved aside
(Q-13690), or is met at the unlink; `hash: <error>`: the segment's file cannot be read for the hash its release names;
`NotCopied`, `HolderNotCopied` and `NotUploaded` wait for the uploads (Q-11542).

**Memory** (roadmap 11.0). A store's memory does not grow with the facts it holds while its consumers confirm what
they are sent. Bounded by configuration:
`limits.window_memory` (the counted bytes of window entries and revised-key entries; a window's allocation can hold
up to as much again while it grows), the ingest queue (`limits.ingest_queue` readings and `limits.ingest_queue_bytes` of data blocks, and the decisions of calls not
yet acknowledged), consumer queues (`limits.consumer_queue` deliveries each, up to twice that with gate transitions, Q-13309, and at most as many handed out and not confirmed), and per log reader at most one segment's
bytes while it follows a segment. Bounded by the store's shape: the registry (about 200 bytes a series), each series'
latest time and lateness reference, and the slow path's caches (8 MiB per reader for
sealed segments' indexes and the maps of their batches, also during one lookup; a batch read again, or appended
since, is read into a buffer of its own length, and anything else in a 4 MiB part of a segment at a time). Of a fixed
size: the commit times of the newest 16,384 batches (up to 1,024 more between two trims), about 0.4 MiB, held
once, by the deliverer (Q-13912). An older one, for the age of a
consumer far behind or a start at a time, is read from the log (`docs/measurements/commit-times.md`). Within
`limits.delivery_memory`, however long a consumer is down or behind: the records kept for the consumers taken in this
run, from the lowest cursor to the last position, the oldest leaving first and read from the log again when needed
(Q-12516); they are freed as the consumers confirm, and none are kept for one not taken in this run, whose take reads
the log again (Q-1201). They are counted at 224 bytes each; with one reading a batch they take up to a quarter more
than the limit. Kept for as long as the process runs and growing with a store's changes and files, not with its
batches: every registry and routing entry, the reset points and losses, one or a few per start, and a name and
positions per log segment and compacted file. A start reads the whole log once, a part at a time (Q-752). **Outside
every bound:** the public `Reader` still holds every fact it has read (roadmap §9), and so does the store's own reader,
opened by the first `facts`, `at` or `interval` call on a `Store`. `series`, `series_stats` and the registry file written after a
routing change and at a clean shutdown are answered from the deliverer's held state (registry and per-series
summaries) once it has taken every batch acknowledged when the call began; otherwise, as when the log cannot be read,
the store's own reader answers, with its error. `losses` and `health` move the loss watch, a log reader of the
writer's process that keeps no facts: each call reads the bytes appended since the previous one and the newest batch
it had read, holding one part of decoded batches and the open segment up to the mark during the call and no segment
bytes between calls; after a shutdown it reads nothing. Kept per loss or per start and outside `window_memory`: the
losses this process found with their regions, the lost ranges the decisions hold, the loss watch's recovery entries
(one per start). A key whose versions outgrow a quarter of the decision budget is read whole from the log at each of its calls, that read held for the call.
After a start whose read of the log was voided part-way (a recovery entry voiding batches taken in an earlier part),
the summaries are rebuilt once, at the first such call, by two reads of the log in parts that keep no facts; they
run under the deliverer's lock, so polls, confirmations and entry calls wait for them, and emits do not (Q-13316). Worst case of the slow path, under the decision lock that
every `emit` and entry call takes: the first read of a segment after a start scans it whole (64 MiB at the default
`segment_size`, about a second at 60 MB/s), later reads only the batches whose event times may hold the key and those
appended since (`docs/measurements/store-emit-throughput.md`).

No tier but hot is built: `StoreConfig::tiers` with a `cold` path is refused with
`OpenError::Config { key: "tiers.cold", reason: "not supported yet" }` (Q-13028); `eviction_age` and `fill_threshold`
are accepted, whatever their values, and not used in this version (Q-13235).

Keys of later sections (leases, `mirror_path`) are listed by their items. One is
fixed already but comes later, with no such key yet: `manifest.rebuild_wait` (roadmap 6.3),
`RebuildWait::After(Duration)` (default 15 minutes) or
`RebuildWait::Never`, how long the store stays read-only while deep cannot say whether it holds a copy of a corrupt
manifest record before it rebuilds provisionally (spec §7 Manifest). The self-repair keys (spec §8 Self-repair,
roadmap 8.5) are fixed too:

| Key | Type | Default | Limits |
|---|---|---|---|
| `repair.acknowledge` | `RepairAcknowledge::Automatic` or `Manual` | `Automatic` | `Manual`: a loss whose re-send stage has ended waits for `acknowledge_losses` |
| `repair.resend_wait` | `Duration` | 24 h | below 292 years; 0: nothing listens for re-send requests, and stage 2 ends at once (Q-242) |
| `repair.lost_tries`, `repair.lost_over` | `u32`, `Duration` | 3, 10 min | `lost_tries` ≥ 1; the scheduled check's lost-object rule, as `RestoreConfig::lost_tries` and `lost_over` (Q-82) |
| `repair.copy_wait` | `Duration` | 1 h | ≥ 10 min and above `repair.lost_over`, else the open is refused; so with `lost_over` set to 1 h or more, set this too. How long the backup must have said nothing of a damaged file's copy before the file may be recorded lost (`LostRefusal::Backup`, Q-13022) |
| `repair.suspect_after` | `u32` | 2 | ≥ 1: this many corruptions within `repair.suspect_within`, seen or not, make the storage suspect (Q-247) |
| `repair.suspect_within` | `Duration` | 30 days | below 292 years: the window of `repair.suspect_after`, back from now; a finding dated ahead of the clock counts within the same distance (Q-13815) |

## Core types (accepted at gate 3.3)
```rust
pub struct Timestamp(pub i64);     // ns since the Unix epoch, UTC; Timestamp::MIN is the least time
pub struct Span(pub i64);          // signed ns; window offsets relative to now, either sign
                                   // Timestamp + Span, Timestamp + Duration, Timestamp − Timestamp and −Span panic on overflow (292 years),
                                   // and so do Timestamp::from_secs, Span::from_secs and Window::rolling, in every build (Q-13444)
pub struct Position { pub generation: u32, pub sequence: u64 }     // Ord; (g, 0) = before generation g
pub struct SeriesId(pub u32);
pub enum Quality { Good, Estimated, Suspect, Bad }
pub enum Value { F64(f64), State(u16), Bool(bool), Text(String), Absent }
pub struct TimeRange { pub from: Timestamp, pub to: Timestamp }    // half-open [from, to), event time
pub struct LocalDate { pub year: i16, pub month: u8, pub day: u8 }
pub struct LocalTime(/* ns since local midnight */);
pub struct ZoneName(String);       // an IANA name; checked against the tzdata release where used
```
- `Absent` is "no value" (spec §2.5): it is recorded with quality bad whatever quality is supplied, and the supplied
  quality is kept for the duplicate rule; to record that a state is unknown, declare a state name for it. NaN and
  ±∞ are recorded as quality bad with no value, flagged and counted (spec §2.5).
- Configuration durations are `std::time::Duration`; `Span` is used only where a sign is needed.

## Errors (accepted at gate 3.3)
```rust
pub enum Refusal {                 // per reading, in Ack; each counted per series
    UnknownSeries, Retired, WrongType, StateOutOfRange, TextTooLong, ChangedAtMissing, ChangedAtUnexpected,
    ReviseOnVersioned, ChangedAtOutOfRange, OffPhase, NotDeclared }
pub enum Wait { QueueFull, DiskFull, UnsyncedClock, SealBlocked, EntryInProgress }   // back-pressure: not a refusal, not a fault
pub enum EmitError {               // per call
    Busy(Wait),                    // try_emit only: nothing was queued
    TooLarge { readings: usize, bytes: usize },   // over the call limits (Writing); nothing was queued
    ReadOnly(Fault), Closed,       // nothing was queued
    OutcomeUnknown(Fault) }        // the call's batch may or may not be stored; never acknowledged; re-send after restart
pub enum OpenError { Locked, NotAStore, UnsupportedFormat { file, found, supported, offset, detail },
    SiteZoneMismatch { configured, in_force }, UnknownZone, Corrupt { file },
    CorruptBesideDamaged { file, segment, lost_whole },   // a corrupt manifest record and a damaged segment (Self-repair): put the segment's bytes back, or, with lost_whole, move its file out of log/
    MarkUnreadable, RestoreUnfinished { files_left }, Config { key, reason }, Misnamed { file, detail }, RegistryMissing { file, series }, Io { path, source } }     // Io: also a segment name or mark that leaves no file id for the segments to come, which its text names (format.md A.12, Q-13837); RegistryMissing: a start that could not use the registry file after a release meets a series, in a compacted file or the registry file, that the kept log does not define, and refuses rather than rebuild the registry without it; series 0 when the start could not name the series (Q-7905); also a start with no series directory past a segment that is gone or cannot be opened and that no compacted file stands in for, `file` naming it (Q-13021); MarkUnreadable: Reader::open, and Store::open when its start leaves no readable mark (format.md A.10); Misnamed: an unlisted sealed segment's header disagrees with its name (format.md A.12); Store::open checks every one, Reader::open those nearest the mark, the rest failing the read that first needs them (QueryError::Misnamed); RestoreUnfinished: Store::open of a directory whose full restore or drill has not finished (files left to install, or its first mark not written and no segment of its generation present; a lost mark after the writer has run is recovered as in a plain store, Q-9180): resume the restore (restore-83 §2.1)
pub enum Fault { Io { op, path, kind }, SyncFailed { path }, NoSpace { path },
    Drill,                         // a restore drill's store refuses writes (spec §8 Restore)
    Superseded { generation: u32 } }   // a restore claimed a higher generation: the store is retired (Backup and restore)
pub enum WriteError { ReadOnly(Fault), Closed, OutcomeUnknown(Fault),      // any call that appends an entry
    NotFinal }                     // acknowledge_manifest_rebuild while the rebuild is provisional (spec §7 Manifest)
pub enum SettleError { Closed, Failed { cause: String } }   // Store::settle (Health and statistics); cause as TreeBehind's; or a release landing in the tree's pass (Q-12200)
pub enum DefineError { Ceiling { limit }, NameInUse, Conflict { field }, Invalid { field, reason }, UnknownZone,
    UnknownSeries, Retired, NotSupportedYet { what },
    LabelLimit(LabelError),        // a definition's labels would pass a label limit (Labels, Q-1041)
    Write(WriteError) }
pub enum LabelError { UnknownSeries, BadKey { key }, Reserved { key }, BadValue { key }, Duplicate { key }, TooManyItems,
    TooManyKeys { limit: usize }, SeriesLimit { limit: u64 }, StoreLimit { which: StoreLimit, limit: u64 },
    Unavailable,                   // label parts being rebuilt (spec §2.1 Labels)
    Write(WriteError) }            // label calls; one bad item refuses the whole call and appends nothing
pub enum StoreLimit { Versions, Bytes }
pub enum QueryError { UnknownSeries, DetailNotLocal { local_from: Option<Timestamp> }, AggregateRefused { reason },
    UnknownZone, NotAvailable { reason }, LostRange { id: Position }, MarkUnreadable,
    UnsupportedFormat { file, found, supported, offset, detail },   // a version refusal, never damage: file is STORE,
                                   // MANIFEST, a segment, the mark, a cursor or registry file (at open) or a `.kvc`; found and supported are format majors, equal
                                   // for an unknown critical element (Q-13278), or for `log/MARK` the mark's own versions
                                   // (format.md A.10); detail says a newer version of kvik wrote the file; offset where the refusal has one (Q-7060). A `.kvc` refused
                                   // so is never marked damaged, quarantined or repaired, and holds release and retirement
    Misnamed { file, detail },     // a sealed segment whose header names another, found when the read first needed it (format.md A.12);
                                   // nothing was taken from it; the call fails again until the file is put right
    Corrupt { file },              // damage, more than 65,536 unlisted segments up to a mark whose own segment is gone among it (Q-13159)
    Io { path, source },
    CutExpired,                    // the read's cut ended first (Reader processes); nothing returned; start again
    NotLive { shape, how },        // how "by a static read": `Tail` given to `read`; how "live": a static-only shape opened in a session
    Busy { running: u32, retry_after: Duration },   // every query slot stayed taken for admission_wait (Admission)
    Idle,                          // a stream unread for 10 s gave its slot up; its last item (Admission)
    WindowTooLarge { readings: usize, bytes: usize },   // a live `Window` whose readings would not fit the reader's idle grant (Q-8339, Q-11951)
    UnknownPoint,                  // a `Tail` from a saved point the resets since leave unknown; start again (Q-10782)
    DirectoryUnavailable { through: Option<Position>, bytes: u64 },  // sealed log past the directories over the allowance; retry (Scan limits)
    TooLarge { facts: u64 },       // the read passes max_scan: estimated before the pass, counted during it (Scan limits)
    LabelsUnavailable }            // label parts being rebuilt; label reads and selections only (Labels)
```
Funnel compilation errors are `ConsumerError::Route` (a funnel refused, spec §4 and §6 Cadence, or a number or time out of range,
Consuming),
`ConsumerError::Pattern(PatternError)` (a name pattern refused, Consuming), and `ConsumerError::RouteCycle` (a route
or a change of `emits`) and `DefineError::RouteCycle` for an alias, each naming the cycle (roadmap 5.2). A
`Start::Position` whose saved point is unknown is `ConsumerError::UnknownPoint`; a `Start::Time` whose position lies
in a compacted file that cannot be read is `ConsumerError::NotAvailable`. Backup errors are added by roadmap
8.2.

## Handles and life cycle (accepted at gate 3.3)
- `Store` is `Clone + Send + Sync`; clones share the one writer. `Consumer` is `Send`, not `Clone`, and owns a share
  of the store. `Reader` is `Send + Sync` and owns its files; `store.reader()` gives one in process.
- `shutdown(&self).await`: new calls on any clone return `Closed`; calls already queued are committed and
  acknowledged; then the final commit and mark sync; the log's threads are joined; the cursor files are written; the
  lock is released. A second open is refused as `Locked` until the cursor files are written. A confirmation that meets
  a shutdown already begun returns `Closed` and is not kept, so what it confirmed may be delivered again (Q-13298).
  Consumers' `next()` returns `None`. On a read-only store nothing is synced; the threads are joined, the lock
  released and the fault returned.
- Dropping the last clone without `shutdown` joins the log's threads without syncing and releases the lock before the
  drop returns; it is equivalent to a process crash (nothing acknowledged is lost), and `kvik health` says so until
  the next start (Q-13677). When the last clone is dropped on one of the store's own threads, or while unwinding, the
  threads are not joined there and the lock is released when the writer thread ends.
- `tick(&self)` runs due timers now: window expiry, held-for and stale-for conditions, scheduled values taking effect.
  The durable backend also closes the losses whose re-send stage ended (Q-12045) and writes the cursor files that are
  due; it runs the timers itself about once a second unless `Env::background_timers` is off. The model backend runs
  them only when the store is called: here, and before every emit and delivery poll (Q-12946).
- A second `Store::open` on the same directory, also in the same process, fails with `OpenError::Locked`; the engine
  keeps an in-process table of open store paths besides the operating-system lock.

## Series
```rust
let id: SeriesId = store.define_series(
    SeriesSpec::new("plant/line-1/temperature",
                    Kind::Gauge { value: ValueType::F64 },
                    "°C")
        .expected_interval(Duration::from_secs(1)),
        // comes later: .durability(Durability::Synced), the default, or Written (spec §2.1 `durability`)
).await?;
store.set_parameters(id, from, ParameterChange::default().lateness_bound(d)).await?;                  // readings with t at or after `from`
store.set_parameters(id, Timestamp::MIN, ParameterChange::default().expected_interval(d)).await?;     // the whole series
store.set_parameters(id, from, ParameterChange::default().retention(RetentionClass::LongTerm)).await?;  // from the entry's position on, whatever `from`
// comes later: store.set_durability(id, Durability::Written).await?;               // from this entry's position on
store.alias(id, "plant/line-1/temp").await?;
store.retire(id, t_r).await?;
let info = store.series(id)?;                 // also by name
```
These calls, and route changes, resolve only after the durable mark has been synced past their entry (spec §3
Commit). The writer forces that mark sync at once rather than waiting for the timed interval, so each call waits for
one mark sync, not for up to the interval. A name has exactly three `/`-separated segments, none empty (spec §2.1
`name`): `define_series` and `alias` refuse a name of another shape, on both backends, with
`DefineError::Invalid { field: "name", .. }` (Q-670). A store whose log holds such a name from before the rule
opens; the series stays readable and writable by id, and an alias of the right shape gives it a name patterns can
select.
Defining a series that already exists with the same specification
returns its id. An expected interval, staleness limit, counter rules or lateness bound the specification leaves unset
is not compared, so a changed default (`limits.default_lateness_bound`, or a built-in one) never refuses an
application's own definition; the series keeps what was resolved when it was defined, and `series(id)` shows it. A
field that is given is compared with the value in force, and `DefineError::Conflict { field }` names the first that
differs (Q-13269); `field` is `"definition"` for the counter rules, the lateness bound, the retention class and
`record_on_change`. The retention class cannot be left unset and is always compared: once changed through
`set_parameters`, the definition must give the new class from then on (Q-13272).
`set_parameters(id, effective_from, change)` takes the fields set in `change` as one entry, or refuses the whole call
and writes nothing; an empty change writes nothing. A lateness bound judges readings with `t` at or after
`effective_from`, replacing every bound set for a later time (Q-13267). An expected interval moves the staleness limit
to 3 × it unless the series was defined with one; past windows are then answered with the new limit, so only
`Timestamp::MIN` (the least time: the whole series) is taken and a later time is `DefineError::NotSupportedYet`
(Q-13266). It leaves the stored summary levels as they are (spec §5.1). Running stale-for conditions take the new
limit at once; one that has fired clears with the next reading, as always. A zero time, or one beyond 292 years, is
`DefineError::Invalid`. A change of the staleness limit itself or of the counter rules is
`DefineError::NotSupportedYet` (Q-13268).
A value out of range is `DefineError::Invalid`, whose `field` is the `SeriesSpec` or `ParameterChange` field, checked
alike on both backends; what is taken is kept to the nanosecond:

| Field | Taken |
|---|---|
| `expected_interval` | 1 ns to `i64::MAX` ns (about 292 years); without a staleness limit at most a third of that, about 97 years, since the limit is 3 × it |
| `staleness`, `lateness_bound`, `retention` (a diagnostic period) | 1 ns to `i64::MAX` ns |
| `kind`, a fixed interval's length | as `expected_interval`, which it is the default of (Q-13443); the phase is from zero to below the length |
| `counter` | `wrap_at` above 0 and finite; `reset_ceiling` 0 to 1, in whole parts per million |

A different kind, value type or unit under the same name is an error; the caller retires and defines anew.

**The durability level comes later** (roadmap 5.5b): `Durability`, `SeriesSpec::durability`, `set_durability` and the
`durability` of `Outcome::Recorded` do not exist yet, and every series is at `Synced`. As designed,
`set_durability(id, level) -> Result<(), DefineError>` appends a parameter change that takes
effect at its position (spec §2.1 `durability`); `enum Durability { Synced, Written }`, `Synced` by default.
`Written` acknowledges and delivers a reading once its batch is written, before its sync (after any default-level
sync already in flight, Q-255). A crash or restart of the process keeps it while the page cache holds it. A power
loss or a kernel crash before its sync returns can remove it: a later start reports `PossibleLoss` with a reset point,
or `DataLost` when a later batch reached the disk and it did not (Q-257). Two removals go unreported (open): a
remount within the boot (Q-250), and a failed sync whose pages are evicted before a restart on the same boot (Q-254).
Every call in this section is synced whatever the level, and a change of level takes effect at its position (Q-256).

An interval series (spec §2.1) has a fixed length and a phase, `IntervalLength::Fixed { d, phase }`.
`SeriesInfo` carries `latest_t` and the optional `lateness_reference` (spec §2.2). Over a released log prefix
`latest_t` counts the released facts too (Q-13610).

## Labels (after 1.0)
Versioned key–value labels on a series (spec §2.1 Labels, §2.3 Label views). Specified and modelled; the `kvik` crate
exports none of these items yet.
```rust
SeriesSpec::new(name, kind, unit).label("room", "kitchen")       // written effective `Always` with the definition
store.define_many(specs).await? -> Vec<Defined>                   // one batch, one sync; Defined { id, labels_ignored: bool }
store.set_labels(id, Effective::At(t), LabelChange::new().set("room", "hall").remove("floor")).await?;
store.set_labels(id, Effective::At(t), LabelChange::new().withdraw("room")).await?;   // as if no change at t
store.set_labels_many(vec![(id, Effective::Always, change), …]).await?;               // one batch, one sync
store.declare_labels(id, &[("room", "hall")]).await?;            // start-up form: sets from now what differs now
pub enum Effective { Always, At(Timestamp) }
pub struct LabelOutcome { pub position: Option<Position>, pub recorded: u32, pub duplicates: u32 }

reader.labels(id)? -> Labels                                      // now, at the call's cut
reader.labels_at(id, t, view)? -> Labels                          // View::Current, AsOf, AsOfTime
reader.label_history(id)? -> Vec<LabelVersion>                    // { key, item, from, position, recorded_at, superseded }
reader.label_keys()? -> Vec<(Key, u32)>;  reader.label_values(&key)? -> Vec<(Value, u32)>   // series counts now
```
- Each label call writes one batch with a forced mark sync and resolves once it is durable, as the calls of Series
  do; labelling many series is one `set_labels_many` or `define_many` call, not one call each. A call that writes
  nothing, every item a duplicate, resolves only once the versions it duplicates are at or below the synced mark,
  and a `declare_labels` likewise for the versions in force it matched (spec §2.1 Duplicates, Q-1040).
- `LabelOutcome.position` is the position of the call's last entry, `None` when it appended nothing: a change left
  empty by the duplicate rule writes no entry (Q-1021). `recorded` and `duplicates` count items; `declare_labels`
  counts a listed key already in force as a duplicate (Q-1027).
- The checks run change by change in the order given, then the limits over the whole call (Q-1023). A label item
  that a definition carries and the rules refuse is `DefineError::Invalid { field: "labels", .. }`; one that would
  pass a label limit is `DefineError::LabelLimit(LabelError)`, carrying `TooManyKeys`, `SeriesLimit` or `StoreLimit`.
  Either refuses the whole definition (with `define_many`, the whole call), which appends nothing (Q-1041).
  Defining an existing series returns its id with `labels_ignored` set when the call carried labels; its labels are
  unchanged. `define_series` returns a bare `SeriesId` and does not report it (Q-884).
- `Labels` maps keys to values. A series with no definition in the kept log has none; its label changes are counted
  in `LogStats.orphaned_label_entries` (spec §2.1 Labels). `SeriesInfo` carries no labels, so listings do not load
  them; `labels(id)` and the reader calls above do.
- Health: `Reason::LabelLimit { which: StoreLimit, used, limit }` at 80 % of a store limit and
  `Reason::LabelSeriesLimit { series, used, limit }` for each series at 80 % of its own (Q-1029), both information,
  not degraded; `Reason::LabelsUnavailable` (degraded) while label parts are rebuilt.
- Reader calls fail with `QueryError::LabelsUnavailable` and writer calls with `LabelError::Unavailable` while label
  parts are rebuilt (spec §2.1 Labels).
- Built by the series labels design's engine step (L2); selectors (`Selector`, `Select::Where`, `When`,
  `reader.select`) follow with its static selection step (L3).

## Writing (accepted at gate 3.3)
```rust
pub async fn emit(&self, readings: &[Reading]) -> Result<Ack, EmitError>;           // waits under back-pressure
pub fn try_emit(&self, readings: &[Reading]) -> Result<Pending, EmitError>;         // Err(Busy(w)) for every `Wait` (Back-pressure)
pub struct Pending;  /* impl Future<Output = Result<Ack, EmitError>> */              // may be dropped
pub struct Ack { pub outcomes: Vec<Outcome> }                                        // one per reading, by index
pub enum Outcome { Recorded { position: Position, outranked: bool, unchecked: bool },   // `durability: Durability` comes later
                   Duplicate, Refused(Refusal) }
impl Ack { pub fn first(&self) -> Option<Position>; pub fn last(&self) -> Option<Position>;
           pub fn duplicates_dropped(&self) -> u32; pub fn refused(&self) -> impl Iterator<Item = (usize, Refusal)>; }
pub struct Reading { pub series: SeriesId, pub t: Timestamp, pub value: Value, pub quality: Quality,
                     pub source: TimeSource, pub changed_at: Option<u64> }           // Reading::new(series, t, value)
store.emit_with(&readings, Intent::Revise).await?;
```
- **One call is one batch unit:** its readings are committed in one batch or not at all, in order. A call is at
  most `min(65,536, limits.ingest_queue)` readings and 8 MiB of data blocks encoded alone, the unit of the batch
  limit, so every batch fits an empty segment (`EmitError::TooLarge` otherwise; the caller splits; Q-111). Several calls may share a batch. Calls from different tasks are ordered by commit.
  A caller sending a backlog puts many readings in a call or keeps several calls in flight: a few callers sending one
  reading a call, each waiting for its acknowledgement, are paced by the sync budget (spec §3 Group commit, Q-12886).
- Any `t` is recorded, `i64::MIN` and `i64::MAX` ns included: there is no refusal for a time (Q-13442). `changed_at` of
  kind `version` takes any `u64`.
- Outcomes are decided at commit (a retirement committed while a reading waits refuses it). Calls share a batch only
  with calls of the same class (spec §3 Batches, Q-255). Levels other than `Synced` come later (Series): a call all of
  whose readings are of series at
  `Durability::Written` goes into a flagged batch, and `emit` and `Pending` resolve once it is written, after any
  default-level sync already in flight; every `Recorded` outcome carries the level it was acknowledged at, here
  `Written`. Any other call resolves at the default level, its outcomes say `Synced`: `emit` and `Pending`
  resolve after the batch's sync and the mark update, and, for a batch holding an entry that is not a fact or the
  first batch in a segment (Q-630), after the mark sync, which the writer forces at once. Batches resolve in commit
  order, so a batch committed after such a batch also waits for that one mark sync (spec §3 Commit).
- **An acknowledgement means durable at its level**, for every outcome: after the sync for `Synced`, the only level in
  1.0; in the operating system's cache for `Written`, which comes later (Series; `LogStats.durable` says how far the
  sync has reached). A call none of whose readings is recorded writes no
  batch; if one of them is a duplicate of a reading queued by an earlier call that is not yet acknowledged, the call
  resolves only when that earlier call does, with its result: its outcomes if that call is acknowledged, its error
  (`OutcomeUnknown`, `ReadOnly` or `Closed`) if not. A call with readings to record resolves with its own batch,
  which is acknowledged after every batch before it (Q-123 (b)).
- Individual readings may be refused (`Refusal`, reported per index); a non-finite value is recorded, not refused.
  A reading of an interval series whose `t` is not an interval start is refused with `Refusal::OffPhase`, and a
  `changed_at` above `i64::MAX` on a series of `changed_at kind` `time` with `Refusal::ChangedAtOutOfRange` (spec
  §2.2, Q-195).
- **Back-pressure** is a wait, with its reason: `try_emit` returns `Busy(Wait)`, including `UnsyncedClock` when the
  call holds a host-stamped reading, and `SealBlocked` while 8 segments wait to be sealed (Q-115 (n)); `emit` waits, and `stats().ingest.waiting` and health name the reason. There is
  no timeout parameter: a caller that must not wait uses `try_emit`. While a definition, a change of a series or of the
  site zone, or a routing change is being committed, nothing later is decided: `emit` waits and `try_emit` returns
  `Busy(Wait::EntryInProgress)` (Q-202, Q-13307).
- `try_emit` never waits for room, for the disk or for an entry being committed. It may still wait briefly for another
  call's decision, which may read the log for a key's earlier facts. It never waits for delivery, nor do
  `consumer.try_emit`, `health()`, `stats()` and `consumer_stats`: these four read what the last call or pass of
  delivery left (Q-13316). A routing change, an alias or the take of a consumer reads the log before it holds up any
  decision, unless another entry was committed meanwhile: it is then decided once more, and counts as being committed
  from before that.
- `stats().ingest.waiting_calls` counts the calls waiting before they are queued, `waited` the time spent so, those
  waiting now included, and `waits` each reason once a call, a `try_emit` that returned `Busy` included (Q-13308).
- **Cancellation:** dropping an `emit` future or a `Pending` cancels nothing. Readings already queued still commit,
  and their outcomes are then visible only in statistics; the caller cannot tell whether they were queued and treats
  the call as unacknowledged (it re-sends; the duplicate rule absorbs the repeat).
- After a fault the store is read-only; a call whose batch may or may not be stored returns `OutcomeUnknown` and is
  never acknowledged (spec §3 Write or sync failure). What consumers get is under Consuming.

## Consuming (funnels)
```rust
let mut consumer = store.consumer("load-shedding", Start::Now, Select::None).await?;   // emits: the series it may emit
consumer.route(Funnel {
    series: Select::Names("plant/*/power".into()),
    operator: Some(Operator::rolling(Aggregate::Avg, Duration::from_secs(600))),
    condition: Some(Condition::above(3_000.0).clear_below(2_500.0)),
}).await?;

while let Some(d) = consumer.next().await {
    match d.kind {
        DeliveryKind::Fact(f) => { /* f.position, f.series, f.t, f.value */ }
        DeliveryKind::Trigger(t) => { /* t.funnel, t.state, t.value, t.coverage */ }
        DeliveryKind::Resync(s) => { /* drop positions above s.forget_above, durably; then confirm the last part */ }
        DeliveryKind::GenerationChanged { from, to } => { /* after a restore */ }
    }
    consumer.confirm(d.id).await?;            // advances the durable cursor
}
pub struct ResyncPart { pub cause: ResyncCause /* Resume | ResetPoint | GenerationChanged | CursorBehindLog | NoCursor */,
    pub forget_above: Option<Position>,       // Some at a reset point: drop every position above it; for a gate's
                                              // consumer it may be below its own cursor (Gates)
    pub part: u32, pub last: bool,            // a resync is 1..n deliveries
    pub funnels: Vec<FunnelState> }           // at most 256 per part; empty unless it ends a resume or is NoCursor
pub struct FunnelState { pub funnel: FunnelId, pub series: SeriesId, pub live: Live, pub condition: Option<ConditionState> }
enum ConditionState { True, False, Unknown }
enum Live { Value(Fact), None, Unknown }
```
- A resync is bounded per delivery: state for many series arrives as several parts, all evaluated at one position
  and all carrying the same `cause` and `forget_above`. The consumer confirms the delivery id of the `last` part
  (confirming an earlier part does nothing); nothing further is delivered until then. `funnels` carries one
  `FunnelState` per funnel and series on the resync that ends a resume (spec §4 Resync). Details in roadmap 5.3.
- `CursorBehindLog`: the consumer's position is in a log segment released after compaction, also when nothing of the
  position's generation is left (Q-4402); the durable backend sends it at the head with the state now and replays
  nothing from a later position (chunk track design §6.2 C3e1, X-7). When a reset point lies between the cursor and the
  head, its `forget_above` is the lowest of theirs (Q-10448).
  A consumer whose next position is in a hole of the log gets it too: at once where the compacted files hold the
  positions (Q-13016), else after an hour's wait (`repair.copy_wait`) in which nothing settled what they are
  (Q-13017). During the wait it is handed nothing, and other consumers go on. Once the positions are recorded lost, it
  gets a `ResetPoint` resync and the facts after them.
- `ResetPoint` with `forget_above: None`: a range the consumer had passed was recorded lost while the store runs, one
  for ranges recorded together. Nothing is to be forgotten; a query no longer finds the facts it was handed there. It is
  best effort: a process killed between the record and the consumer's cursor file sends none later (Q-13990).
- `GenerationChanged` in a restored store (Q-8960, Q-9182): every take with no cursor to resume, a new consumer's
  included, is sent a resync of cause `GenerationChanged` rather than `NoCursor`, for as long as the store runs in the
  restored generation. Each such resync is preceded by a `GenerationChanged` delivery, so Q-8960's report-once default does
  not hold for it, and a consumer taken again before it confirmed a resync is sent `GenerationChanged` whatever the first cause (Q-1450).
- During a restore a condition evaluation with no local detail, and live state whose fact may not be local yet (spec §2.3), are
  `Unknown` (spec §2.3, §6 Conditions): the evaluation is skipped and counted (`evaluations_unknown`), the latch is
  unchanged, the resync carries `Unknown` for that funnel, and the first evaluation with detail is delivered as a
  `Trigger` if it differs from the latched state, or there is none.
- A delivery carries `id` (a position for a fact delivery; funnel and sequence for a condition delivery, on a fact
  or on the timer, valid until the next resync), `flags` (`replayed`,
  `future`; on a trigger also `approximate_edges` and `restoring`; on any delivery `unchecked`, when local data it
  rests on could not be read during this run, spec §2.4, Q-750) and the times needed to judge its age.
- `start` gives the position before the start (spec §4 Resync): the last position for `Start::Now`, the position
  before the first fact at or after T for `Start::Time(T)` (over a released prefix, read from the compacted files'
  commit times; `ConsumerError::NotAvailable` if one cannot be read, or if the batch may lie in log positions that are
  missing or damaged and not recorded lost), and for `Start::Position(point)`, which takes a
  `SavedPoint { position, stamp }` (spec §7 Readers, Reset stamp and saved points), the position, or the lower
  position it is void above; an unknown point refuses the registration with `ConsumerError::UnknownPoint`. A new
  consumer receives no resync and starts after that position, unless that position is below the kept log or in a hole
  the compacted files serve: it then
  first receives a resync of cause `CursorBehindLog` with `forget_above: None` (Q-8090). A consumer whose cursor file was lost (missing or
  unreadable at a start) first receives a resync of cause `NoCursor` whose `forget_above` is that position, carrying
  each funnel's state, a transition since its latches are lost (Q-131). A consumer with a cursor file resumes after
  it, whatever `start`. A refused take changes nothing, its `emits`
  included: the slot and the start point are checked before the change is committed (Q-13310).
- The waker of a waiting `next` or `confirm` must only schedule its task (Threads).
- A waiting `next` is woken only for its own consumer: a delivery queued for it, a catch-up, a transition, a resync,
  an entry in a batch, or its own confirmation freeing room; another consumer's deliveries and confirmations never
  wake it (Q-1119). The backends differ on when a consumer is woken after an `emit`: the durable backend wakes it
  shortly after, from the delivery thread; the model backend wakes it inside `emit`. Either way a `poll` always
  sees a delivery whose `emit` returned.
- The delivery thread also writes the cursor files due and runs the timers. While a disk hangs in such a write, no
  consumer is woken and no timer fires unless a call takes the batches or runs the timers: a condition on silence can be
  late by as long as the write hangs. Health names the write once it has lasted a second (`CursorWriteSlow`), and a
  consumer that polls with a timeout is not affected (Q-13318).
- **After a fault** every waiting `next` is woken, and every consumer gets the same answer, whatever failed: first
  what is ready, then what its timers still owe, then its end. At the end `next` gives `None` and `try_next` gives
  `Err(ConsumerError::Write(WriteError::ReadOnly(fault)))`, the fault `health()` names; until then `next` waits and
  `try_next` gives `Ok(None)`. No batch commits any more, so what the timers owe is bounded from when the fault was
  first seen: a stale-for by its staleness limit and duration, a held-for by its duration, a window by its width and
  its series' staleness limit, a gate by its longest hold, its `stale_after` and its window, each after the last fact
  ahead of now takes effect. A consumer of facts, or of a threshold with no such fact, ends at once. A failed
  confirmation ends no consumer by itself (Q-13321). One exception: after a failed write of a cursor file nothing
  further is delivered, owed triggers included (Q-13322). What a consumer still behind did not get is delivered after a
  restart. The
  model backend gives the same answer; its faults take effect at the next open, so none meets a consumer that waits.
- A consumer that is behind reads the log again on its own thread, in `next` or `try_next`, with nothing held that another
  consumer, `confirm` or an emit needs; one such read is made at a time, within `limits.delivery_memory`, and another
  consumer that is behind waits for it. A read that fails is counted (`refresh_errors`) and nothing is skipped: `try_next`
  reads again at its next call, and a waiting `next` is woken to read again after a second, at most once a second, also on
  an idle store (Q-13323).
- `confirm` is cheap and batched; the cursor is written at most once a second, at once when the confirmation changes
  a latch (it returns once the file is synced, Q-132), on shutdown and when a resync carrying `forget_above` is
  confirmed.
- At most `limits.consumer_queue` deliveries are handed out and not confirmed. At the bound `try_next` gives
  `Ok(None)` and `next` waits until a confirmation frees room, so a consumer confirms at least once every
  `consumer_queue` deliveries, and never from a task that first awaits another `next`. The parts of one resync are
  handed out whole (Q-13306). Other consumers and their timers are unaffected. `ConsumerStats.unconfirmed` is the
  count.
- A resync may carry `forget_above` = X: the consumer must drop every position above X from its de-duplication
  memory, its own last confirmation included, because such a position can now name a different fact (spec §3
  Recovery rule 3, §4 At-least-once). It confirms that resync only when the forgetting is durable wherever that
  memory is kept; nothing further is delivered until it does. Records it keeps outside the engine at those positions
  are copies of facts the store may no longer hold; the engine never asks for them to be deleted and does not protect
  them. A resync without `forget_above` requires no forgetting of positions.
- A consumer that emits readings uses its own handle, `consumer.try_emit(&readings)`, or its own task, never the
  delivery callback. A reading on a series outside the consumer's `emits` is refused with `Refusal::NotDeclared` and
  counted.
- A windowed funnel (`operator` with a rolling width) is evaluated by a fold per series and width, seeded by its
  first evaluation and fed by each fact; a gate's window input has its own fold per run (spec §6 Windows). The
  deliverer's half of `limits.window_memory` covers these folds and its recent facts: the recent facts yield first,
  down to half of it, then the fold holding the most bytes is shed. A shed fold reads its window at each evaluation,
  from the facts and, for a funnel, from the summary tree where it answers, until nothing reads its series and width or
  a reset drops the folds: the results are unchanged, each read of facts counts in `slow_path`, a funnel fold's read also
  in `window_reopens` (a gate fold's does not yet, Q-9852), and `window_shed` rises. A window read from facts costs
  about 35 times the held cost (measured on a store with a released log, growing as the window fills, Q-9851); one read
  from the tree about 3 ms an evaluation at 30 days and 30 ms at 400 (`docs/measurements/wide-operators.md`, Q-8116):
  watch `window_shed` and raise `limits.window_memory`. The seed runs on the deliver thread: about 0.1 s for one fold over a day
  of 1 Hz readings and 12 s for 200 such folds at one attach (measured, `examples/fanout.rs --seed`, Q-9720).
- A funnel's operator may be up to 24 hours wide on any series it is allowed on, and up to 400 days wide (Q-8112) where
  the summary tree serves it. On the durable backend a width above 24 hours is refused `NotSupportedYet`, with the
  reason, over an interval series (Q-12759), over a series with no expected interval or one above 60 s (Q-12927), and in
  a store opened with its tree off (Q-12931); so is any width above 400 days. A gate's window has no such limit:
  it is made of facts, whatever its width (Q-12930).
- The window of a wide operator is made of the tree's quarter-hours, and an evaluation reads at most 24 hours of it as
  facts (Q-12926). While the tree cannot answer enough of the rest (the first moments after a start, a rebuild, a
  backfill over more than a day of the window, or from the moment a loss below the tree's checkpoint is found or
  recorded until the tree has been written again without it, spec §5.6), the evaluation is **deferred**: it has no
  value, reads no fact and moves no threshold or on-change condition, and the next evaluation tries again, so it ends by
  itself once the tree is back. `window_deferred` and `evaluations_unchecked` count it. What is delivered meanwhile is
  flagged `unchecked`: a stale-for trigger, which has no value, and a resync, in which a threshold or on-change
  condition keeps its latched state (Q-12929). A crossing that begins and ends inside a deferral is not delivered.
  Health does not degrade for it (Q-12928) until a window has been deferred at every evaluation for more than two
  checkpoint intervals, 30 minutes: `WindowDeferred` then names how many windows, the width of the one deferred longest
  and for how long, until an evaluation has a value (Q-13583). A backfill of a wide window after the tree was discarded
  can take hours. A tree that stays behind is `TreeBehind`. Opening the store with its tree off leaves a wide operator
  in force deferred until it is opened with the tree again: its evaluations and flagged deliveries count in
  `LocalDataUnreadable` too.
- A fact taken before the consumer's first poll after a restart is inside the durable resync, not delivered after it;
  the order of a restart's deliveries may differ between backends.
- Routes may be added and removed while running; each change is a log entry and takes effect at its position. A
  route, a change of `emits` or an alias (`store.alias`) that closes a cycle between consumers is refused with the
  error `RouteCycle`, naming the cycle (spec §4 Routing). Routes are kept across restarts: `route` with a funnel equal
  to one in force returns that funnel's id and writes nothing, keeping its latch, so an application may route its
  funnels at every start, as the example does (Q-91 (c)).
- A name pattern, in a funnel or in `emits`, has exactly the three `/`-separated segments of a name, each a literal
  or `*`, which matches one whole segment (spec §4 Funnel, Q-88). It is refused when routes are compiled, on both
  backends, with `ConsumerError::Pattern` and a `PatternError`, checked in this order: `TooLong { len }` (over 255
  bytes), `Segments { found }` (not three segments), `EmptySegment`, `PartialWildcard` (a `*` inside a segment, such
  as `plant/line-*/power`). There is no escape: a name segment holding `*` is matched only by `*`. Two patterns
  overlap when, segment by segment, they are equal or either is `*`; an id overlaps a pattern when any name of its
  series matches it, aliases included. A funnel in force whose pattern the grammar refuses (one a log held before
  it) is read as built, each segment a literal and `*` alone a wildcard, and is refused when routed again, not
  returned as the funnel in force; a stored `emits` so refused is refused when declared again (Q-670 (b)).
```rust
#[non_exhaustive]
pub enum PatternError { TooLong { len: usize }, Segments { found: usize }, EmptySegment, PartialWildcard }
```

A funnel's numbers and times, checked alike on both backends before its series are looked up:

| Field | Taken |
|---|---|
| levels, dead-band | finite; the clear level at or below the activation level, the dead-band at least 0 |
| `n` of held-for and stale-for | 0 to `i64::MAX` ns (about 292 years) |
| an operator's width | above 0, to `i64::MAX` ns; the durable backend takes at most 24 hours, or 400 days where the summary tree serves it (above), else `NotSupportedYet` (Q-8112) |

### Gates
In-store conditions on one stream (spec §6 Gates). The model backend serves them from its judgement
(`kvik_model::gate`); the durable backend judges them in the writer's process, one engine per consumer taken in
the run; a window input is judged by a fold per series and width in that engine, and a window cadence below 1 s is
refused `NotSupportedYet` (Q-8153, Q-1583). Its cursor file holds the gate cursor
and a checkpoint (`format.md` A.15): a second take in the same run, and the first take after a stop or a crash,
receive the unconfirmed transitions again under their ids, flagged `replayed`, handed out before or not (Q-12815); beyond `conditions.replay_max`, without
a cursor file, or in another generation the gates are rebuilt from history at the take (`set_by` `None` until a
transition moves the instance, across later restarts too), counted `gates_reseeded` (Q-2080, Q-2087, Q-2160). A
consumer that watched and stopped before its first cursor write has no cursor file: its gates are rebuilt at the next
start, so its start transitions never arrive and the resync carries their states. A reset point after the checkpoint (a recovery entry, a lost
range) is met during the replay: the transitions before it are replayed, every instance is seeded again where it lies with no transition,
and the replay goes on; the resync at the reset point carries `forget_above`, and the consumer forgets transition ids
with `at` above it (Q-1140, Q-2170). A loss recorded at or below the checkpoint since it was written, on the same boot or
another, is a reset point too, though the consumer's cursor is past it: nothing is replayed, the gates are rebuilt from
the facts that are left, counted `gates_reseeded`, and a resync of cause `ResetPoint` (or the `Resume` that ends the
resume, when nothing follows the cursor) comes before the facts after the cursor, with `forget_above` below the loss.
Its position is the cursor, or the last batch left when the tail of the log is lost and that is lower. It comes again
until it is confirmed, then not again (Q-13653 to Q-13658). On the durable backend a `watch` returns once its gate is
judged, so its start transition is ready then, and a consumer's take once its gates are rebuilt. A window's look-back,
and a take's replay or reseed, are judged beside the writer: emits and other consumers go on meanwhile, while this
consumer's deliveries above the watch, and any resync, wait for it (Q-13449, Q-13802). The model backend replays without bound (Q-2085) and judges
a reset point the same way.
```rust
let id = consumer.watch("bathroom-humidity", Gate::levels(Input::value(humidity), [
        Level::above(70.0).clear(65.0).hold_up(Duration::from_secs(120)),
        Level::above(85.0).clear(80.0),
    ]).stale_after(Duration::from_secs(600))).await?;    // GateId; equal spec under the name: same id, nothing written
consumer.watch("pump-faults", Gate::set(Input::value_each(), [Value::F64(0.0)]).each("plant/*/code")).await?;
consumer.unwatch("bathroom-humidity").await?;
while let Some(d) = consumer.next().await {
    match d.kind {
        DeliveryKind::Transition(t) => { /* t.from, t.to: GateState; act unless d.flags.replayed; de-duplicate by t.id */ }
        DeliveryKind::Resync(s) => { /* s.gates: each instance's state now and the TransitionId that set it */ }
        _ => {}
    }
    consumer.confirm(d.id).await?;
}
pub struct TransitionId { pub at: Position, pub due: Option<Timestamp>, pub condition: GateId, pub series: SeriesId }
pub enum GateState { Unknown, Stale, Level(u8), Match(bool), Value(Value) }
pub struct Transition { pub id: TransitionId, pub name: String, pub series: SeriesId,
    pub from: Option<GateState>, pub to: Option<GateState>,      // None: the instance starts / leaves
    pub cause: TransitionCause /* Fact { position, t } | Timer { due, kind: Hold | Stale | Mature | Window } | Entry { position } */,
    pub value: Option<Value>, pub event_time: Option<Timestamp>, pub now: Timestamp }   // flags: the delivery's
pub struct GateInstanceState { pub condition: GateId, pub series: SeriesId, pub state: GateState, pub set_by: Option<TransitionId> }
// DeliveryId::Transition(TransitionId); ResyncPart.gates: Vec<GateInstanceState>; consumer.gates() -> Vec<(GateId, String, Gate)>
```
| Item | Rule |
|---|---|
| Kinds | `Gate::levels(input, levels)` (1 to 16 boundaries, rising; each `above(at)`, `.clear(c)` with `c ≤ at`, `.hold_up(d)`, `.hold_down(d)`), `Gate::set(input, values)` (1 to 64, none `Absent`, numbers finite, text 1 to 255 bytes; `.hold_on(d)`, `.hold_off(d)`), `Gate::change(input).deadband(x)`; on any, `.stale_after(d)` and `.each(pattern)` (a name pattern, at most 256 instances, and 12,288 across a consumer's `Each` gates, Q-1143, Q-2163); every duration at most ten years, and a width, a cadence or `stale_after` above zero (`Duration`). |
| Inputs | `Input::value(series)` or, under `.each`, the series-free `Input::value_each()`; `Input::window(series, width, aggregate)` (series-free `window_each(width, aggregate)` under `.each`; naming a series and `.each` together is refused, `GateError::Selector`) with `.min_coverage(thousandths)` (0 to 1,000, default 500) and `.cadence(d)` (default 1 s). A series by id or by name; a name resolves when the routing entry commits. |
| Naming | A name is unique within its consumer (1–64 bytes, the series-name segment grammar). `watch` with an equal spec returns the id in force and writes nothing (a set's members compare in order, as written, Q-1811), so applications watch at every start, as `route` (Q-91 (c)); a different spec under a name in force is refused (`ConsumerError::Gate`). `watch` and `unwatch` are routing entries and take effect at their positions. |
| Delivery | Transitions at a position follow that position's fact deliveries; timer transitions in `TransitionId` order. Each instance starts with a transition from `None` (state now at the watch or join, its holds seeded from up to twice the longest hold of history, at most 24 h, spec §6 Gates, Q-1145) and an `Each` instance that leaves ends with one to `None`. A series that starts to match while an `Each` holds 256 instances, or its consumer's `Each` gates hold 12,288, is refused, counted once (`instances_refused`), and joins, with its start transition, at the first definition entry that finds room (Q-1143, Q-2163). Timers run on the commit clock (provisional, Q-1393). |
| Resume | One gate cursor per consumer: the last confirmed `TransitionId`, or the frontier of the last confirmed resync, kept with a checkpoint at or after it (Q-1391). On resume: transitions after both, `replayed`, under their first ids, then a resync carrying `gates`; an overflow catch-up that dropped transitions ends with one too, cause `Resume` (Q-2002). A judgement that reaches a fact in a released segment (a window, the look-back at a watch, a future fact not yet in effect) is made without it, live or replayed: the transitions, their ids and the states in `gates` can then differ (Q-13410). Beyond `conditions.replay_max` (default 24 h or 1,000,000 facts, measured from the checkpoint), or from a checkpoint in a released segment (Q-13407), nothing is replayed and the resync alone carries the states, `set_by` `None`, counted as `transitions_not_replayed`. |
| Limits and errors | 4,096 gates per consumer, 65,536 per store. New errors: `ConsumerError::Gate(GateError)` with `GateError` { `Levels`, `Set`, `Deadband`, `Duration`, `Coverage`, `Selector`, `Pattern(PatternError)`, `Name`, `NameInUse`, `NoSuchGate`, `TooMany` } (Q-1581); `set_by` is `None` after a reseed (Q-1392). Constants `MAX_GATES_PER_CONSUMER`, `MAX_GATES_PER_STORE`, `MAX_GATE_LEVELS`, `MAX_GATE_MEMBERS`, `MAX_GATE_INSTANCES`, `MAX_GATE_NAME`, `MAX_GATE_DURATION`. |
| Raw series | A consumer watching raw series receives at attach and after a restart each watched series' latest value with its event time; deliveries carry event time (built with the public API, conditions step 3, Q-1140). |

## Reader processes (accepted at gate 3.3)
```rust
pub fn Reader::open(cfg: ReaderConfig) -> Result<Reader, OpenError>;   // { dir, env, lease_refresh: 30 min, cut_max_age: 30 min, memory: 64 MiB, query_slots: 4, admission_wait: 2 s, max_scan: None, scan_uncovered: false, query_bytes_per_sec: None, query_rows_per_sec: None, light_units_per_sec: None, repair: as StoreConfig::repair }; blocking
pub fn refresh(&self) -> Result<ReaderState, QueryError>;              // re-reads mark, manifest tail and new entries; renews the lease when due
pub fn store_id(&self) -> [u8; 16];   // added for the export (Q-196): the id read at open; no file read, no lease renewal
pub struct ReaderState { pub durable: Position, pub epoch: u64, pub generation: u32, pub stamp: ResetStamp, pub lease_renewed_at: Timestamp }
pub struct ResetStamp { pub sequence: u64, pub nonce: u64 }      // zero before any reset (spec §7 Readers)
pub struct SavedPoint { pub position: Position, pub stamp: ResetStamp }
pub fn check(&self, point: SavedPoint) -> Result<PointCheck, QueryError>;   // refreshes first; reads no byte at the point
pub enum PointCheck { Kept, VoidAbove(Position), Unknown }
```
- Every read call first reads the mark and the entries appended since the reader's last call, so it sees data up to
  the mark at call time, and runs under that cut: the manifest epoch, the durable position and the reset stamp
  (spec §7 Readers). A call's file work does not grow with the store's age: one read of the mark (two after a pass
  that took something), the manifest checked by path and read only past what the reader holds, the new bytes, and no
  directory listing once the reader has caught up; the mark's and the followed segment's descriptors stay open between
  calls (Q-3281, Q-3282), but where the platform cannot tell that an open file was removed (Windows) each read of the
  mark opens it by path. In the writer's process a call at the writer's durable position reads no file, unless the writer has
  published a manifest record since the reader's last call, when it reads the manifest's new records; one past
  it reads only the mark and the new bytes (invariant W-3, Q-3280). The lease names the lowest epoch of the reader's live cuts and
  records the highest epoch read; it is written at open, and by any call when either would change or once half of
  `lease_refresh` has passed; a long
  iteration renews it as it advances. A reader takes the current epoch at every lease renewal and holds an older
  one only while a cut of its own needs it. `lease_refresh` is at most 30 minutes (Q-13446). There is no
  background task. `store_id` is the exception: an additive item (Q-196), it returns the store id (`format.md` A.1)
  read with the descriptor at open and reads nothing. On the model backend it is drawn from the environment's entropy
  at creation and kept while the process lives.
- A reader opened in a process stays current across compaction, merges and repairs of the running writer; it does
  not need to be opened again.
- A cut lives at most `cut_max_age` (default 30 minutes; at most an hour, the grace period of retired files; zero is
  refused with `OpenError::Config`) from the last manifest check that found its epoch current; a read still running
  under it then, or under a cut whose lease a renewal found gone or changed (a reader stopped for over
  an hour), ends with `CutExpired` and the caller starts again. A call whose pass is discarded because the reset
  stamp changed while it read reads once more under the new cut; a second change is `CutExpired` too (Q-850).
- `CutExpired` returns nothing and is always safe to retry. A call returns it when its cut ended (age, a lost lease, a
  reset during the call, or a release that unlinked log it reads, before its first lookup or after one planned its
  reads: RC-18, Q-7881, Q-12937); retry after a pause. A store with no start and no reset in progress does not return
  it for a call shorter than `cut_max_age` (Q-4601).
- Calls on one reader from several threads run at once. Calls that arrive together share one read of the mark; a call
  that arrives while one runs waits for the next, so it still sees the mark as of its start; no call holds a lock
  while it computes its result, so none waits for another's work (Q-902). A call's cut is that of the view the shared
  read published, and its `cut_max_age` runs from that read, not renewed during the call (Q-903).
- Roadmap 5.1 ships `facts`, series lookup and `refresh` for reader processes, on the reader process of `kvik-log`
  (roadmap 4.6). Roadmap 5.4 adds `live`, windows, `buckets` and calendar results, evaluated from the facts the
  reader holds (a tree checkpoint plus the log since it serves them from roadmap 7.1). A reader process keeps its
  own window clock, `now`, from its open. It has no instant of the writer's last commit, so it measures the live
  staleness of an observed series from the commit time of the batch that holds the live-state fact (Q-140): it can say
  stale while the writer's process, refreshed by a late fact or a revision since, says fresh.
- `reader.health()` reports what the files hold (loss reports), not the writer's counters.
- From roadmap 9.0c a reader process holds per series the bounded latest-value state of the series directory
  (`format.md` A.18) and the registry, not every fact: it continues the newest valid directory and reads the log above
  it, and serves `live`, `series` and `losses` from that, looking a fact up in the log where the state cannot tell
  (Q-1003, Q-1004). `facts` and `at` read the log at the call's cut through the segment indexes (Q-1060); windows,
  `buckets` and calendar results fold the series' current facts in their span from the same reads, one call at one
  cut, and hold no more than the cap and one bucket's fold per series and, under `Resolution::Auto`, up to `max_points + 1`
  facts per series until they pass it, and the results (roadmap §9, Q-1130); `buckets_of`, `window_of`
  and `facts_of` read several series in one pass over the log (Q-1131). The fact index is built only to
  find damage (Q-1060) or for a broken state (Q-1006), which takes the definitions below the kept log from the
  compacted files and searches there for live values too (Q-13289, Q-13598). While one compacted file is damaged such a
  state refuses the fact count of every series, and `live` of each whose newest fact in the log is no later than all
  the file may hold, naming the file, whether or not a prefix is released, until the file is recorded lost or the
  reader is opened again. A whole state still answers both, but for `live` of a series whose newest fact may lie in the
  file: a reader that passed over damage in the log, with no series directory to continue from above it, refuses it as
  above (Q-13608).
- `memory` caps what a reader's queries allocate together (default 64 MiB; under 32 MiB is refused with
  `OpenError::Config`), a stream's rows not yet taken by the caller included: a read that needs more works in more
  passes over narrower event-time ranges, down to one key's positions, with equal results at any cap (Q-1063,
  Q-1067, Q-1068), sized before they are read from the counts the reader's lookups hold (Q-1132). Decoded
  summary-tree blocks are kept within the cap, in the cache's share less the lookups' cache (Q-2440). Outside it: each
  open summary-tree part's directory and one block per part of the lookup in hand, about 1 MiB of a query's own state,
  the fact index a reader builds once, and then keeps, to find damage a read met (Q-1060, Q-1069), and the bytes of
  the last segment the reader's refresh read, up to `log.segment_size`, kept so that the next refresh reads only
  what is new (Q-1069). Rows a stream holds give way to
  another read that needs the room, and the stream reads that part again: at 32 MiB a held part above about 7 MiB
  leaves too little for any other read on the reader, an `at` included, so interleaving such reads with a stream row
  by row costs work that grows with the square of a part's rows. Results are unchanged (Q-1067, Q-1096).
- A reader's first read of the log reads the index of every sealed segment once, in time that grows with their number,
  and keeps a summary of them, at most 4 MiB of the lookups' cache; each later read extends it by the segments sealed
  since and opens, of the sealed ones, only those that may hold what it asks for (Q-12697). A store whose summary does
  not fit, from about 130,000 series, has every index looked at by each read (Q-12829). A read as of a time looks at
  each segment newer than its answer (Q-12938).
- A reader whose `facts` or `at` took facts from a sealed segment that is then removed with no record naming the removal
  fails each of those calls that could need it, by the series, times and positions asked for, with `NotAvailable` until
  the loss of every position it held is recorded (Q-13254) or the reader is opened again
  (Q-12696). It does not once recorded losses hold every position the segment held: it then answers
  as a reader opened anew does (Q-13151, Q-13453). Nor does it where the live compacted files cover every position
  through that segment: its next call passes over it, as over a released prefix, and reads every fact (Q-11661); key
  lookups over a gap the removed segment leaves, all of it covered, read its positions from the compacted files
  (Q-11662). A stream or `at`
  ends with `NotAvailable` when a segment goes that way between two of its passes and a later pass could need it (Q-951,
  Q-1066, Q-12936).
- Between calls a reader keeps the bytes of the log segment it follows up to the mark, so that a call reads only
  what is new: at most one segment's bytes (`segment_size`, 64 MiB by default) per reader handle while it follows a
  segment. They are freed when it moves to another segment; a whole earlier segment read in one call is freed at
  the end of that call. The store's own delivery reader holds the same.

The command-line tool's commands, `range`, `at` and `summary` among them, are listed at the top of `cli/README.md`, and
its exit statuses, including 3 for a refused `record-lost` and 75 for an expired cut (which can end a `range` after some of its facts), under "Exit status".

## Reading
```rust
let now = reader.live(id)?;                                   // latest valid value, with staleness; Live::Unknown (spec §2.3)
let w = reader.window(id, Window::rolling(Duration::from_secs(600)), Aggregate::Avg)?;   // also Window::between(Span, Span)
// WindowResult { value, coverage, from, to, flags }
let series = reader.buckets(id, range, Resolution::Auto { max_points: 2_000 })?;   // chart query: Vec<Bucket>
// Bucket { from, to, count: u64, min: Option<Value>, max: Option<Value>, mean: Option<f64>, coverage, flags,
//          sum: Option<f64>, increase: Option<f64>, resets: Option<u64>, regressions: Option<u64> }
let day = reader.calendar(id, date, Aggregate::Integral)?;   // site time zone
let day = reader.calendar_in(id, date, zone, Aggregate::Integral)?;   // a named IANA zone for the whole span
let (start, end) = reader.interval(id, t)?;                 // the interval of an interval series' reading at t
// Several series in one read of the log, each result as the one-series call gives it (Q-1131):
let charts = reader.buckets_of(&ids, range, Resolution::Auto { max_points: 2_000 })?;   // Vec<ChartData>, in ids' order
let tiles = reader.window_of(&ids, Window::rolling(Duration::from_secs(600)), Aggregate::Avg)?;   // Vec<WindowResult>
let rows = reader.facts_of(&ids, range, View::Current)?;   // Facts: event-time order, then series, then position

pub fn facts(&self, id: SeriesId, range: TimeRange, view: View) -> Result<Facts, QueryError>;   // accepted at gate 3.3
pub struct Facts;   /* impl Iterator<Item = Result<FactRow, QueryError>> */   // streams pass by pass at one cut, bounded memory
pub enum View { Current, AsOf(Position), AsOfTime(Timestamp), History }
pub struct FactRow { pub series, pub t, pub position, pub received_at, pub value, pub quality,
                     pub supplied_quality, pub flags: FactFlags, pub changed_at: Option<u64> }
pub fn at(&self, id: SeriesId, t: Timestamp, view: View) -> Result<Option<FactRow>, QueryError>;   // the fact in force at t
pub fn snapshot(&self) -> Result<Snapshot, QueryError>;   // roadmap 9.0c: static reads at one cut and one `now`
pub struct Snapshot;   // live, series, fact_count, losses, select, state, now, and facts, facts_of, at, window,
                      // buckets, calendar as the reader's calls at its cut; owned, Send + 'static, cheap to clone
pub fn read(&self, q: &Query) -> Result<ReadAnswer, QueryError>;   // on Reader and Snapshot: a Query answered once
pub enum ReadAnswer { Latest(Vec<(SeriesId, Live)>), At(Option<FactRow>), Facts(Facts), Window(WindowResult),
                      Buckets(ChartData), Calendar(WindowResult) }                 // #[non_exhaustive]
```
- `facts` streams at the cut taken when it is called. An error item is the last: `CutExpired` once the cut is
  `cut_max_age` old, its lease was found gone, or the mark's reset stamp or generation changed (Q-1061); rows already
  yielded are to be dropped and the read started again. As of a time it reads as of the last position whose batch was
  committed by then, newest generation first (Q-1064).
- `snapshot` answers `live`, `series` and `losses` at one cut, with `now` taken when it is made (Q-1005). Like any
  read under a cut it ends with `CutExpired` once the cut is `cut_max_age` old or its lease was found gone, and the
  caller takes another. `facts`, `facts_of`, `at`, `window`, `buckets` and `calendar` answer as the reader's call of
  the same name made at the snapshot's cut and `now`: a position or time above the cut reads as the cut, and a stream
  holds the cut itself, so it may be read after its `Snapshot` is dropped. On the durable backend a read after a reset
  under the snapshot is `CutExpired`, never rows of the new epoch. The model backend has no cut: it holds the results
  taken when it was made and a clone of the in-memory store taken then, so each model snapshot costs a copy of the
  store and keeps answering from it. `fact_count(id)` is the facts recorded for the series at the cut: a series
  directory entry's `fact_count` (`format.md` A.18) and the facts read after it (Q-1056).
- `read` answers a `Query` (Live reads) once, as its typed call does: `At`, `Facts`, `Window`, `Buckets` and
  `Calendar` as `at`, `facts_of`, `window`, `buckets` and `calendar`, and `Latest` as `select` then `live` of each
  member at one snapshot. Each `ReadAnswer` variant holds that call's result unchanged; `Facts` holds the stream, so
  `read` gathers nothing. `Tail` has no static read and is `NotLive`; a `Window` other than a rolling one opened in a live
  session, and `At` and `Facts` as of a position or time, are `NotLive` until live reads serve them. The live `Answer` (an `Opened`
  event's result) is a separate type (Q-10150).
- `at` returns the fact with the greatest event time ≤ `t` that a window can credit (not bad quality, not displaced),
  as `view` selects it (for a versioned series, the version the view selects), with its `changed_at`; `None` if there
  is none. It lets a client show, for example, the issue time of the value a window's leading stretch carries in.
  The leading-edge credit (spec §6 Edge stretches) uses that fact only while `t` is within its S; `at` returns it
  regardless, and the caller compares `t` with the fact's `t` + S (S from `series()`).
- A read that looks a fact up by its log position fails when a log segment that might hold that
  position cannot be read, its header included; one whose header does not decode is never taken as absent. A
  segment that cannot hold the position does not fail the read (Q-10840, Q-10842).
- Read calls are synchronous and blocking; an asynchronous caller runs them on its blocking pool. Ranges are
  half-open in event time, so none holds a reading at `Timestamp(i64::MAX)`; `at` does (Q-13442).
- A span no `Timestamp` can bound is `QueryError::Invalid`, never cut short: a window relative to `now` or an
  `interval` that leaves the range of `i64` nanoseconds (from September 1677 to April 2262), and a calendar day or
  month that does not lie whole in it. `Resolution::Step` takes 1 ns to `i64::MAX` ns and at most 1,000,000 buckets;
  `Resolution::Auto` takes any `max_points`, 0 as 1.
- `Resolution::Auto` picks the finest step of 1 minute, 15 minutes or a whole multiple of 15 minutes that yields
  at most `max_points` buckets, and raw facts when the range is short enough. Each bucket merges the widest stored
  nodes it holds whole (15 minutes, 2 hours, a day) and folds its edges and changed spans from facts; the result is
  the same as from facts alone. Every bucket carries count and coverage so a chart can show gaps. `min` and `max` are over
  the readings in the bucket only (spec §5.2), so they are `None` when no reading starts in it, while `mean` (for a
  gauge, time-weighted: integral ÷ covered seconds, spec §6 Aggregates) can still be present from a value carried in
  across the bucket's start.
- Data is stored in UTC; a zone only defines calendar days and months. `calendar` takes site-zone days as spec §5.7
  defines them, also across a zone change; `calendar_in` and calendar windows that name a zone use that zone
  throughout, evaluated as a window over the UTC data (spec §5.7). A period or calendar window with an edge outside the
  range of `Timestamp` (whole UTC days: 1677-09-22 to 2262-04-10) is `QueryError::Invalid`, in both backends (Q-13043).
- `interval` is an error for a displaced reading (spec §5.4).
- Every result type carries the flag `restoring` while a restore is bringing detail back (spec §8 Restore);
  `WindowResult.flags` also carries `approximate_edges`, with `from` and `to` giving the span evaluated (spec §6
  Old spans). A window with no span over local detail is the error `DetailNotLocal`, never an empty result. On an
  interval series it also carries `apportioned` and `displaced` (spec §5.4, §6).
  Whether `facts` fetches detail that is not local itself is decided with roadmap 8.2; in section 4 all detail is
  local.
- All reads see only durable data. A reader in another process sees data up to the durable mark.
- A reader that reads a recovery entry drops what it took above the entry's `after` (spec §7 Readers). A position
  kept for later use is kept with `ReaderState.stamp` as a `SavedPoint`; `reader.check(point)` judges it against the
  resets since (spec §7 Readers): kept, void above a position, or unknown (start again). `Start::Position` takes
  the same answer: kept starts at the point, void above X at X, both lowered to the last position (Q-1401);
  unknown is `ConsumerError::UnknownPoint`. A point judged after a restore is unknown until restore records carry
  their stamps (Q-1400).
- A query engine integration (a table provider) is layered on these calls and is not part of the core crate.

### Admission
```rust
pub fn last_query_stats(&self) -> Option<QueryStats>;   // the last heavy read's; None before one and on the model backend
pub fn statement(&self) -> Result<Statement, QueryError>;   // one slot, taken before the cut, held until the Statement and its snapshot's clones drop
pub struct Statement { /* not Clone; Send + 'static */ }
impl Statement {
    pub fn snapshot(&self) -> &Snapshot;              // clones read at the same cut under the statement's slot
    pub fn admission(&self) -> Option<&QueryStats>;   // this statement's own; None on the model backend
}
pub struct QueryStats { pub admission: Admission, pub waited: Duration, pub as_of_files: u64 }   // non-exhaustive
pub enum Admission { Shared, Local }
```
- A **heavy** read takes a query slot before it takes its cut: `facts`, `facts_of`, `window`, `window_of`,
  `buckets`, `buckets_of`, `calendar`, `calendar_in`, and `at` as of a time (it may read the compacted files' commit
  times, Q-8327). Every other call is light and takes none. With no slot free a heavy read tries again every 20 ms up
  to `ReaderConfig::admission_wait`, then fails with `Busy`, having read nothing, holding nothing and leaving
  `last_query_stats` as it was. Every call tries at least once, so `Busy` means every slot was taken at its last
  try, also with a zero wait (Q-10222). Slots are first come, first served within a process and unordered across
  processes. A `Snapshot`'s heavy calls (`facts`, `facts_of`, `window`, `buckets`, `calendar`, `at` as of a time) and
  `read` of a `Facts` query take a slot per call in the same way; the snapshot's cut is already held, so the wait
  ages it by at most `admission_wait` (Q-10220).
- A `Facts` stream holds its slot until its last item, or until its consumer leaves it unread for 10 s: it then
  gives the slot up and its next item, the last, is `Idle`. The release comes at the next look after the 10 s:
  within a second, or at once when a heavy read of the same reader is waiting (Q-10540); after a burst of reads
  then a pause it can be two looks late, about 2 s. Every other heavy read
  gives its slot up when it returns.
- **Shared** admission: the store's slot files under `leases/` (`format.md` A.12), one per `StoreConfig::query_slots`,
  bound the heavy reads of every process that can open and lock them. The operating system frees a slot when its
  holder's process dies. **Local** admission: a reader that finds no slot file it can open and lock (a store whose
  writer never ran this version, a directory it may not read) admits by a semaphore of `ReaderConfig::query_slots`
  of its own; the cross-process bound does not cover it, and `QueryStats.admission` says so (Q-8337).
- After a lowered `query_slots`, or a slot file deleted by hand, admission may exceed the count by the readers still
  holding the removed files, until they end (Q-8338).
- **Scan limits.** `ReaderConfig::max_scan` bounds the facts one `facts` or `facts_of` read scans. A read whose
  estimate passes it fails with `TooLarge { facts }` before it takes its cut or reads a block; the estimate covers
  every log segment an earlier read of the same reader met, however many, so a reader's first read, or one the estimate
  misjudges, is bounded as it goes: it ends mid-stream with `TooLarge` once the facts its passes read, parts read
  again included, pass `max_scan`, and holds nothing after that item (Q-11170). In a store of many thousand segments
  too, a read can so be refused by its estimate before it reads anything. Other heavy calls are not bounded by it yet
  (Q-11172). The estimate spreads a segment's facts evenly over its span and can run high, so a read whose
  true count is at or below `max_scan` can be refused before its pass; raising `max_scan` is the remedy (Q-11320).
- A reader open across a restore into its directory takes the restored store at its next call: it knows what a reader
  opened then knows and serves no fact the restore set aside. Its snapshots, cursors and streams from before end with
  `CutExpired`, and a live session's queries are told as of a new generation: `Reset` to the origin, then `Lagged`
  for the facts not sent again (Q-13891).
- A reader opened with `Reader::open` reads the sealed log its series directories do not cover, up to 64 MiB or the
  longest sealed segment, whichever is more (`format.md` A.18, Q-11321). Past that its call fails with
  `DirectoryUnavailable { through, bytes }`, which is to be retried: a running writer rebuilds the directories, and
  the reader seeds again at its next call; `ReaderConfig::scan_uncovered` reads the log anyway, slowly,
  for a store whose writer is down (the tool's `--scan`). A writer's own reader always scans (Q-11171).
- `statement` is a heavy read: it takes a slot before its cut and returns a `Statement` guard, with no idle
  release; one statement of several reads (SQL, `kvik-sql`) holds one slot (Q-11161, Q-11280). Its snapshot, every
  clone of it and every `Facts` stream from them read under that slot and take no other; it is given up once the
  guard and all of them have dropped (Q-11689). On the model backend it wraps `snapshot` and admits nothing.
- **Budgets.** `ReaderConfig::query_budgets(bytes, rows)` gives each heavy read, and each statement, a token bucket
  per second with one second banked; the first 16 MiB of a read are free. A read past its budget waits on its own
  thread, never the writer's. Bytes are charged at the decoded rows' size (Q-12035). A statement's one-shot calls
  and streams charge the statement's budget. `ReaderConfig::light_units(n)` takes one unit per light call (`live`,
  `at`, `series`, `interval`, `check`) and per `snapshot` opened (Q-12131); a call whose wait for its unit would
  pass `admission_wait` fails with `Busy { running: 0, retry_after }`, taking no unit (Q-12130). A rate of zero is
  refused with `OpenError::Config` (Q-13447); any `admission_wait` is taken. With nothing
  configured no budget code runs.
- **Pressure.** While the writer's status file carries the pressure flag (ingest back-pressure, held for a status
  interval after it ends) and the file is at most two intervals old, budgets refill at half rate; a running read
  looks again each second. A reader sees the flag only through the status file, so with no status interval a reader
  in the writer's process is never halved (Q-12132).
- `waited` is the time spent waiting for the slot plus budget waits inside the call (a stream's later waits are
  not counted, Q-12036), on the reader's clock; `as_of_files` the compacted files read to place an as-of time below
  the kept log. A model-backend reader admits nothing.

### Live reads

```rust
pub fn session(&self) -> LiveSession;                                            // default pacing
pub fn session_with(&self, o: SessionOptions) -> Result<LiveSession, QueryError>;
pub struct SessionOptions { pub min_batch_interval: Duration, pub poll_interval: Duration }  // 200 ms ≥ 20; 100 ms ≥ 10
pub enum Query { Latest(Selection), Tail { sel: Selection, start: Start }, At { series, t, view },
                 Facts { sel, range, view }, Window { series, window, aggregate }, Buckets { series, range, resolution },
                 Calendar { series, period, zone: Option<ZoneName>, aggregate } }  // #[non_exhaustive]; zone none: the site zone
pub struct Selection { pub select: Vec<Select> }                                  // #[non_exhaustive]
pub struct LiveOptions { pub max_rows: usize, pub max_backlog_rows: u64, pub max_backlog_bytes: u64 }  // 10,000; 1,000,000; 64 MiB
impl LiveSession { pub fn open(&mut self, q: Query, o: LiveOptions) -> Result<LiveId, QueryError>;
                   pub fn cancel(&mut self, id: LiveId) -> bool;
                   pub fn next(&mut self, timeout: Duration) -> Result<Option<UpdateBatch>, QueryError>; }
pub struct UpdateBatch { pub durable: Position, pub now: Timestamp, pub events: Vec<(LiveId, LiveEvent)> }
pub enum LiveEvent { Opened(Answer), Appended(Appended), Updated(Updated), Corrected { series, span, rows },
                     Reset { above }, Gap { first, last }, Lagged { from, to }, Joined { series, info, index, part },
                     Left { series }, Closed(CloseReason) }
pub enum Answer { Latest(Vec<(SeriesId, Live)>), Tail, Facts, At(Option<Fact>), Buckets(ChartData),
                  Calendar(WindowResult), Window(WindowResult) }                                    // Part: Live(Live), Rows(Vec<Fact>)
pub enum Updated { Live { series, live }, Buckets { series, buckets: Vec<Bucket> }, Chart { series, chart: ChartData },
                   Window { series, result: WindowResult } }                      // #[non_exhaustive]
pub fn select(&self, s: &Selection) -> Result<Vec<SeriesId>, QueryError>;      // on Snapshot: the static members
```
- A live read is a query opened in a session: its `Opened` is the result at the cut of the next batch, then each
  batch brings every live read of the session to one durable position and one `now`. `next` computes the batch when
  called (no thread, no queue) and returns one only when an event changed; batches are at least `min_batch_interval`
  apart, and `next` sleeps rather than turns while it waits. In the writer's process one thread reads each commit
  once and wakes only the sessions whose live reads it can change; a session no
  commit touches costs nothing until a `Latest`, `Buckets` or `Calendar` falls due, and rounds holding nothing it selects never count to its
  backlog (Q-1118). A reader process reads the mark once a poll interval, and refreshes in full when it moved and at
  least once a second (Q-1010, Q-1015). Within a batch a live read's events come `Reset`, `Gap` or `Lagged`, `Opened`, `Joined`
  and `Left`, `Corrected`, then `Updated` and `Appended`, then `Closed`.
- `Latest` holds each selected series' live state, as `Snapshot::live` gives it at the batch's cut and `now`:
  `Updated` replaces one, `Joined` inserts a series at `index` of the selection's order and `Left` removes one (a
  definition, a name given, a retirement; Q-1012). A result that changes with `now` alone (a value falling due,
  staleness passing) is updated at its due time with no new fact.
- `Tail` delivers the facts of the selected series in position order as they become durable, chosen by what was
  known at each fact's position (Q-895); it has no static read. `start` is the consumers' `Start`: `Now` delivers
  from the cut of its `Opened`; `Position(point)` above the point as `Reader::check` judges it (kept: the point;
  void above X: X; both lowered to the mark; unknown: `QueryError::UnknownPoint`); `Time(t)` the facts committed
  at or after `t`, as a consumer's `Start::Time` (Q-10784). A static read and a `Tail` compose by position: the
  `Tail` starts at the read's cut as `Start::Position` (Q-11141). The start is resolved by `open`, and a `Tail` from a
  start opens only before the session's first batch, else `QueryError::Invalid` (Q-10781). Catch-up is read from the
  log at most `max_rows` facts a batch, every live read of the session at that batch's cut, unpaced, and is never
  `Lagged` by the backlog limits (Q-8331, Q-10783). The batch that ends the catch-up is given even with no event, at
  the cut the session goes on from; it is the only batch that may carry none, and a `next` returning `None` during
  catch-up does not mean it is over (Q-11140). A start below the kept log gets one `Lagged { from, to }` with
  `to` the last released position and delivery goes on at `to + 1`; that span can be read by event time only
  (Q-8305). At most `max_rows` facts per batch: the batch's
  cut stops there for every live read of the session (Q-1014). A consumer more than `max_backlog_*` behind the mark
  gets `Lagged { from, to }` and continues at the mark; the facts between may be read statically (Q-1013). So does
  one whose reader passed over facts it had not read, their segments released or removed meanwhile (Q-13296).
- `Facts` holds the static read of its selection, range and view (`Current` or `History`) at each batch's cut: its
  `Opened` carries no rows and tells the consumer to drop what it held; the rows follow in `Appended` batches of at
  most `max_rows`, in event-time, series, position order, every live read of the session going on meanwhile. Until
  the last has come the consumer holds the static read up to its last row. A new fact after every row held is
  `Appended`; one at or below the last row held is `Corrected { series, span, rows }`: the consumer drops its rows of
  `series` with `t` in `span` (one key's time) and takes `rows`, the view's rows there at the cut up to the last row
  held (Q-11360). A series joining the selection comes with its rows held in `Joined`'s `Part::Rows`, one leaving by
  `Left`. A reset, a loss or a lag opens it again: `Opened`, then every row again (Q-11361).
- `At` holds `at(series, t, view)` at each batch's cut: `Opened(Answer::At)`, then `Corrected` whose `rows` is the
  whole new result (0 or 1 fact) when a fact at or before `t` changes it, also one that simply came after the last
  (Q-11362). An `At` of a series the store does not know is refused by `open`. Neither shape depends on `now`, so an
  idle one reads nothing.
- `Buckets` holds `buckets(series, range, resolution)` and `Calendar` the period's result so far, each at the batch's
  cut and `now`: `Opened(Answer::Buckets)` or `Opened(Answer::Calendar)`, then `Updated::Buckets` with the buckets
  that changed, each replacing the held bucket with the same `from`; `Updated::Window` with a calendar result; and
  `Updated::Chart` with the whole chart while an automatic resolution answers raw facts or changes form (Q-11500,
  Q-11501). The range is fixed; one ending ahead of `now` has an open bucket, which a fact in `t` order extends with
  no read, and a late or corrected fact has the buckets it touches read again. A result on an observed series moves
  with `now`: it falls due at bucket and period edges, and is brought to `now` by every batch the session gives
  (Q-11503); between edges, with no other batch, a consumer holds the open bucket as of `UpdateBatch::now`. One wholly before `now`, or on a scheduled or forecast series, reads nothing while idle. `open` refuses
  an unknown series, a range or step the chart rules refuse, and a calendar aggregate or zone the static read
  refuses (Q-11502). A reset, a loss or a lag opens either again.
- `Window` is live for a rolling window only (`Window::rolling(width)`, `[now − width, now)`; any other window is
  `NotLive`): `Opened(Answer::Window)`, then `Updated::Window` at each batch whose cut or `now` changes it, over the
  current, good readings as `window` reads them. A fold keeps whole minutes and reads only the window's edges and
  the times a batch's facts touch, each a static read at the batch's cut kept within one grant of the reader's cap;
  an idle one reads nothing, and it holds no cut between batches. A read refused or above the grant is never shown as
  the window: the batch carries `Corrected { series, span, rows: [] }` (drop the held result) and the `Opened` follows
  in a later batch. `open` refuses a window whose readings would not fit the reader's idle grant with `QueryError::WindowTooLarge`
  (Q-8339), and what the static read refuses. It does not fall due by itself: between batches a consumer holds it as
  of `UpdateBatch::now` (Q-11830). A reset, a loss or a lag opens it again.
- Nothing is silently wrong (Q-1011): a reset is `Reset { above }` (drop what is held above it) and a fresh `Opened`
  (a `Latest`'s whole result; a `Tail`'s says it goes on from `above`); positions found lost, by the session's read,
  by another read of the process or recorded by a start, are `Gap { first, last }` (drop what is held between them;
  a `Latest` is opened again), in the batch that first could carry a fact inside them, a batch the row limit stops
  included. Facts a reader passed over because their segments were released or removed before it read them are
  `Lagged` to a `Tail`, and every other live read of the session is read again at that batch's cut: opened again, or a
  `Latest` judged and an `At` answered again (Q-13296). An error of the shared read, such as `NotAvailable` for a
  segment that cannot be read (Q-951), is returned by every `next` it lasts (Q-1016).
- A session whose `next` was not called for `cut_max_age` is closed: its next call, whether or not anything else read
  meanwhile, returns `Closed(Idle)` for each live read at once. A `next` still waiting counts as being called. Dropping
  the session cancels them all. The model backend computes each batch again from its head; it has no resets or
  losses and no pacing.

### Provisional streams (Q-1109)

```rust
pub fn provisional(&self, o: ProvisionalOptions) -> Result<Provisional, QueryError>;   // on Store
pub struct ProvisionalOptions { pub series: Vec<SeriesId>, pub max_behind: usize }    // empty: every series; 65,536
pub const PROVISIONAL_MAX_BEHIND: usize = 1 << 20;                                    // max_behind is 1 to this
impl Provisional { pub fn next(&mut self, timeout: Duration) -> Option<ProvisionalEvent>;
                   pub fn try_next(&mut self) -> Option<ProvisionalEvent>; }
pub enum ProvisionalEvent { Accepted(Accepted), Durable { through: u64, mark: Position },
                            Withdrawn { first: u64, last: u64, cause: Withdrawal },
                            Lagged { first: u64, last: u64, after: Position }, Closed }      // #[non_exhaustive]
impl Accepted { pub fn seq(&self) -> u64; pub fn durable(&self) -> bool;
                pub fn facts(&self) -> impl Iterator<Item = &ProvisionalFact>; }       // Clone; shared, not copied
pub struct ProvisionalFact { series, t, value, quality, supplied_quality, flags, changed_at }  // a Fact with no position
pub enum Withdrawal { OutcomeUnknown, NotStored }                                       // the writer's EmitError
```
- Opt-in: nothing changes for consumers, live reads or acknowledgements, and a store with no stream open does no
  fast-path work. Spec §4 Provisional streams gives the promises. The model backend and reader processes have no fast path
  (`QueryError::NotAvailable`); `max_behind` out of bounds is `QueryError::Invalid`.
- A stream opens at the next accepted call; a call already being decided when it opens is either before it or seen
  by it. `next` computes what is due when called (no thread, no queue of its own) and returns events in this order:
  `Lagged`, `Withdrawn`, `Durable`, `Accepted`, then `Closed` alone. A call is delivered as soon as its writer queues
  it; `durable()` says whether it already was. `Durable { through }` covers every call delivered with
  `seq ≤ through` and not withdrawn; `mark` is the durable position read; it is sent only when it covers a call
  delivered provisional, and `through` may also cover calls missed in a `Lagged`. `Withdrawn` names a range: drop
  the calls delivered in it that no watermark covered; its cause is the outcome the writer was given (`Withdrawal`).
  `Lagged` names the calls missed and `after`, below every fact among them; once durable they can be read there. A
  call larger than `max_behind` on its own is delivered whole, the lag ending before it (Q-1110).
- `Closed` follows a shutdown or the store's drop once the writer has stopped. A writer that stops without either (a
  panic) withdraws every call delivered, and `Closed` waits for the shutdown or drop (Q-1110).
- `seq` is per open of the store: after a restart a stream starts afresh, and anything kept from a provisional
  reading that no watermark covered was withdrawn by the stop (Q-1109).
- A waiting stream is woken by a call accepted or settled that holds a series it selects, or by a shutdown. It reads
  the durable position every 5 ms while it holds a call acknowledged ahead of its sync (`Durability::Written`, which comes later) and
  while the store is closing and its writer has not yet stopped.
- A stream takes at most 4,096 calls from the ring per hold of the ring's lock, which the writer also takes to
  publish a call: a stream catching up holds the writer up by at most that much (`docs/measurements/fast-path.md`).
- With a long gathering window (`log.sync_interval_floor` and `log.min_sync_interval` both at, say, 1 s), a
  provisional stream still sees each call within about a millisecond; acknowledgements, consumers and watermarks
  follow the window.

## Health and statistics (types accepted at gate 3.3)
```rust
pub enum Health { Ok, Degraded { reasons: Vec<Reason> }, ReadOnly { cause: Fault, reasons: Vec<Reason> } }
impl Health { pub fn needs_attention(&self) -> bool; }   // false for Ok, Closed and reasons that are information
impl Reason { pub fn needs_attention(&self) -> bool; }   // false for DiskFilling at Notice and SetAside
pub enum Reason { DataLost(LossReport), IngestWaiting(Wait), DiskLow { free: u64 }, DiskCritical { free: u64 },
    DiskFilling { paths: Vec<PathKind /* Hot | Cold | Mirror */>, level: FillLevel /* Notice | Warning */,
                  used: Option<f64>, free: u64, days_left: Option<f32> },
        // spec §3 Disk space ladder: a report only; not listed while the low or critical mark holds on that file system
    SealBlocked { file_id: u64 }, SegmentDamaged { file_id: u64 }, SegmentUnreadable { file_id: u64 },
    ListingBlocked { file_id: u64, waiting: u64 },
        // a damaged or unreadable sealed segment that no manifest record lists, with `waiting` ≥ 1 sealed segments of
        // its generation behind it: none of them is listed, so none is backed up, compacted or released (Q-13026).
        // One per generation; a segment still being described raises nothing (Q-13229)
    StrayFile { file: String /* its path in the store directory, as "log/<name>.kvl" or "log/<name>.kvl.aside-<n>" */ },
    Other { reason: String /* a log reason this version does not name, in its debug form */ },
    ManifestRebuilt { epoch: u64 /* the rebuild record's own epoch */, provisional: bool },
    ManifestHeld { cause: ManifestHold /* Corrupt, Contradicts { detail: String }, CleanUp { error: String } */ },
        // until the store opens again nothing is compacted, with compaction on or off (Q-13035)
    BackupStalled { since: Timestamp, queued_files: u64, error: String }, BackupRefused(BackupRefusal),
    RestoreLimitNear { bytes: u64, limit: u64 },
        // while a backup is attached, from three quarters of `limit`: a restore of it writes a list of the log segments,
        // `bytes` long at most, to its manifest, and none is possible once that is over `limit`, 256 GiB,
        // about two billion segments. Beside BackupStalled, not in place of it (Q-13746)
    Superseded { generation: u32 },    // with Fault::Superseded; until the process ends
    SetAside(SetAsideReport),      // information, not degraded (Q-90)
    LossesUnknown { error: String },
    LocalDataUnreadable { readings: u64, deliveries: u64, evaluations: u64, regions: u64 },
        // decided this run with a check unmade for want of local data (Q-750, Q-925); damaged regions no lost range
        // and no loss this process reports stands for, at every start until repaired or recorded as lost (Q-755, Q-929)
    CompactionBehind { lag: Duration, cause: CompactionCause },
        // the chunk job more than an hour behind its oldest listed, uncompacted segment, counted from no earlier than
        // the writer's start; cleared below half an hour. CompactionCause: Share, Stalled { file_id }, Held,
        // OutOfSpace, Failed, Stopped (a step panicked: no more compaction until the next open, Q-4111)
    WindowDeferred { windows: u64, width: Duration, lasting: Duration },
        // funnel windows wider than 24 hours (each a series and a width) without a value for more than 30 minutes
        // together, as the summary tree does not answer; `width` and `lasting` are of the one deferred longest (Q-12928, Q-13583)
    FilesRefused { free: u64 },    // the disk takes no new log segment though `free` bytes are free, as without inodes or over a quota (Q-13813)
    ManifestLong { bytes: u64 },   // the manifest has 1 GiB or more, which every open reads; it is refused above 256 GiB (Q-13158)
    CursorWriteSlow { consumer: String, waited: Duration },  // a cursor file write, or a wait for one, over a second; the longest (Q-13319)
    TreeBehind { cause: String },  // summary-tree checkpoints failing or overdue, also while the tree catches up after a bulk load (Q-2756); reads stay correct (design 7.1b)
    CompactedFileDamaged { generation: u32, file_id: u64, error: String },  // a compacted file failed a reader's check or a read-back; reads over its range return an error until its copy is swapped in, it is made again or the process restarts, after which its next read finds the damage again
    StorageSuspect { corruptions: u32, within: Span },    // repeated corruption (spec §8 Self-repair, Q-247); losses a restore carried from its source are not counted (Q-13815)
    LabelLimit { which: StoreLimit, used: u64, limit: u64 }, LabelSeriesLimit { series: SeriesId, used: u64, limit: u64 },
    LabelsUnavailable }            // Labels: the limit reasons are information, not degraded
// The writer's status file (`format.md` A.18) carries these reasons as codes, so `kvik health` shows them from another
// process. The command prints its table, then exits 1 while its reader's health, or a status file no older than twice
// its interval, needs attention, whether or not the file is partial; while a file of any age says that the store turned
// read-only; while a writer holds the store beside a file that is older or absent; and while none holds it beside an
// older file that no `shutdown` marked as its last, or one that does not read: the store was killed or dropped, or lost
// power; a file from before the mark, or with no interval, fails nothing here (Q-13227, Q-13674 to Q-13677, Q-13828, Q-13829).
// An ingest wait counts there once it has lasted 10 s (Q-13678); `Store::health` lists it at once
pub enum BackupRefusal { NoConditionalWrites, NoChecksums, OtherStore, WrongKey, ReleasedLog, BackupMissing,
    ForeignClaim { generation: u32 } }   // non-exhaustive
pub struct SetAsideReport { pub first: Position, pub last: Position, pub facts: u64,
    pub commit_time_first: Timestamp, pub commit_time_last: Timestamp }
pub struct LossReport { pub identity: Position, pub kind: LossKind /* DataLost | PossibleLoss */,
    pub cause: LossCause /* Corruption | TruncatedTail | LostInBucket | InvalidContent | Unknown */,
    pub first: Option<Position>, pub last: Option<Position>, pub file_id: Option<u64>, pub bytes: u64,
    pub readable_commit_blocks: u32, pub mark_state: MarkState /* Readable | Missing | Unreadable | Stale */,
    pub boot_id: Option<[u8; 16]>, pub commit_time_before: Option<Timestamp>, pub commit_time_after: Option<Timestamp>,
    pub cursors_missing: Vec<String>, pub recorded: bool, pub acknowledged: bool /* closed, by any outcome */,
    pub absorbed: Vec<Position> /* recorded losses folded into it, Q-1108 */,
    pub state: Option<LossState> /* None for a PossibleLoss */ }
pub enum LossState { Found, Copying, AwaitingResend { until: Timestamp }, AwaitingOperator, Closed(Closed) }
pub enum Closed { Restored { positions: u64 }, ResendEnded, Operator }
pub fn losses(&self) -> Vec<LossReport>;                    // every loss, for ever; Store and Reader; a
                                                            // Snapshot's states are read from the manifest at the call (Q-11589)
    // a commit time is what the reader knows: until a start records a loss, readers may differ in it (Q-1071)
pub async fn acknowledge_losses(&self, identities: &[Position]) -> Result<(), WriteError>;
pub struct ResendRequest { pub identity: Position, pub first: Position, pub last: Position,
    pub received_after: Option<Timestamp>, pub received_before: Option<Timestamp>,
    pub series: Option<Vec<(SeriesId, Timestamp, Timestamp)>> /* None: every series */, pub until: Timestamp }
pub fn repairs(&self) -> Repairs;                           // Store only; an Iterator: every open request, then
                                                            // each new or changed one; None while none is open (Q-11890)
pub async fn repair_done(&self, identity: Position) -> Result<(), WriteError>;
pub enum Alert { Corruption(CorruptionReport), StorageSuspect { corruptions: u32, within: Span },
    Fault(Fault), BackupFailed { since: Timestamp /* when the stall began, or of the first refusal in this process
    since an attach last passed (Q-12746) */ } }
pub enum CorruptionId { File { kind: u8, file_id: u64, epoch: Option<u64> /* its quarantine record; None until
    written */ }, Range(Position), ManifestRecord { epoch: u64 } }   // one per finding (`format.md` A.14)
pub struct CorruptionReport { pub id: CorruptionId, pub found_at: Timestamp, pub loss: Option<Position>,
    pub repaired: bool, pub kept: Option<PathBuf> /* the damaged file kept beside its copy, relative to the store
    directory: data/<N>.damaged-<e>, or log/ for a rebuilt segment (Q-11113) */ }
pub fn attention(&self) -> Vec<Alert>;                      // Store and Reader; empty: nobody needs to look. A Reader
    // in another process gives Corruption and StorageSuspect only, the latter by its own ReaderConfig::repair; it
    // knows no fault and no backup. A superseded store gives its Fault and no BackupFailed; a drill gives no Fault. The
    // model backend never gives BackupFailed (Q-12747)
pub async fn acknowledge_corruptions(&self, ids: &[CorruptionId]) -> Result<(), WriteError>;
// CorruptionReport: `found_at` Q-7340; `repaired` Q-7341: the file has its copy, or a file made again from its inputs
// took its place (Q-13113). A finding two losses share names the last of them in `loss`,
// and acknowledging that one names it seen; for a compacted file lost under two, either does (Q-13601).
// acknowledge_corruptions leaves out an id no record shows (Q-7342); acknowledge_losses writes one manifest record, and
// ends a repair_done of the losses it closes (Q-13714). A reader process takes the repair keys of its own
// ReaderConfig::repair (Q-11588). LossState::Copying is given by the writer, once a copy has answered in this run
// (Q-12877), and by the model backend; Closed(Restored) counts the whole range (Q-12878). The engine writes closing
// records of outcome 1, also after the swap that brings the last file back (Q-249), then of outcome 2: at a start that
// can write, then from the maintenance thread, which looks about once a second, and at each tick (Q-12045). The model
// backend has no thread and takes that step at its open and at each tick only (Q-12748). ResendRequest.series
// comes from the index of a listed segment that verifies, the span being the whole segment's; None where it does not,
// where the loss reaches outside the segment, and after a restart until the segment is read again (Q-12743). The model
// backend gives neither series nor receive times. A loss whose lost
// file's copy may still answer is handled as under Manual (AwaitingOperator once its wait ends). Queries of
// facts return the rows of a loss closed as Restored at once, `live` counts them, and a fact of it sent again is a
// duplicate, also in a run opened while the file was lost (Q-13257). One sent again while the file was lost stays
// recorded twice (Q-13611). record_file_lost and
// lost_check also run from the command line as `kvik record-lost` and `kvik lost-check` (cli/README.md).
pub struct CompactedFile { pub generation: u32, pub file_id: u64 }   // as Reason::CompactedFileDamaged names it
pub struct RecordLost { pub file: CompactedFile, pub accept_unreadable: bool, pub abandon_sources: bool }   // new(file), setters
pub struct RecordedLoss { pub report: LossReport, pub abandoned: Abandoned }
pub struct Abandoned { pub segments: Vec<u64>, pub kept_inputs: Vec<u64> }   // file ids; empty without the flag
pub async fn record_file_lost(&self, call: RecordLost) -> Result<RecordedLoss, RecordLostError>;   // Store only
pub fn lost_check(&self, file: CompactedFile, abandon_sources: bool) -> Result<Abandoned, LostRefusal>;   // Store and Reader; writes nothing
pub enum RecordLostError { Write(WriteError), Refused(LostRefusal) }
pub enum LostRefusal { NotCompacted, RangeUnsupported, JobHolds, ReadsClean { cleared: bool },
    Unreadable { error: String }, ListingFailed { error: String }, LogHolds { file_id: u64 },
    FileHolds { file_id: u64 }, InputsHeld { file_id: u64 }, Backup, ManifestHeld }
// Checked in this order: the generation (NotCompacted), an existing loss (its report), Backup for a file known as
// damaged, ManifestHeld, NotCompacted, RangeUnsupported or JobHolds, the read-back, Backup again, the listing, then
// LogHolds, FileHolds, InputsHeld.
// record_file_lost reads the whole file back from the device, in one step and ungoverned so far; a match refuses
// ReadsClean and lifts a quarantine the device does not bear out, an IO error is damage only with
// accept_unreadable. It syncs and lists data/ and the log directory inside its step, and after it searches what is left
// for the newest times of the file's series; a second call waits for that, and a reader opened meanwhile may be refused
// (Q-13114, Q-13850). A second call for a file already lost returns the same report. A file whose range meets a loss
// already recorded joins it: the report is that loss's, possibly under a lower identity, with the file's own in
// `absorbed` (Q-13290). Its `recorded` is false where the file's loss joined one found in the log that no record holds
// yet.
// Backup: a copy of the file in the bucket may still replace it. It is refused
// so, in a store with a backup (one attached in this run, or a copy or restore record in its manifest):
//   - with no attach tried in this run: with no end (Q-13024). A call refused by its first checks is no try;
//   - with every attach so far failed or given up: for repair.copy_wait from the first of them, or from when the file
//     was found damaged if that is later;
//   - with a backup attached: until the copy is judged lost, or for repair.copy_wait from the latest of the attach,
//     the finding, the bucket's last answer for the file and the last turn that found the manifest held (Q-13022).
// An answer is the object absent, other or bad, or whole; also one there that is not fetched for want of disk space, or
// that this file system cannot swap in (Q-13023). An object there whose download gets no answer, or that the key does
// not open, is none. A try to put a fetched copy in the file's place counts as an answer, unless the copy was fetched
// for a finding lifted since. The times are of this run and in memory. A file already damaged in health is refused
// before it is read; any other is read back first and refused after a mismatch or an accepted IO error, which also
// brings its copy, so a file whose copy may come is never recorded lost by the call that finds it damaged (Q-11303).
// lost_check reads nothing and takes the file as damaged; Reader::lost_check never answers Backup, since a reader
// does not know what the bucket said. Accepted limits: the thread that asks also
// uploads, so one upload longer than repair.copy_wait lets the wait pass unasked; and the command line attaches no
// backup, so it can only be refused (Q-13259). Each repair from a copy not yet named seen keeps the
// damaged file beside its replacement (`CorruptionReport::kept`): one more copy of the file on disk until the
// corruption is acknowledged and the writer has run for an hour, removed within the hour after (Q-11114). Store::lost_check
// stops short of the read-back and returns Ok where the call would fail with WriteError (a read-only store);
// Reader::lost_check judges from the catalogue and an unsynced listing of the log and data directories, with no damage marks, and returns what the writer's check would except JobHolds and the writer's hold, and a FileHolds the writer's start marks would pass (Q-7598, Q-9510); ManifestHeld for a manifest it cannot read;
// with no manifest at all it returns NotCompacted (Q-7776). After a power loss a writer's start over a damaged
// compacted file opens degraded naming it, so the loss can still be recorded (Q-7800), unless the file holds a
// definition the start cannot find elsewhere, the registry file does not read or stops below the file, or the
// abandon_sources (Q-7100, Q-7696): when some direct input of the file is no longer present (no whole-file source),
// LogHolds and InputsHeld are passed over and listed instead of refused: (1) part of the range released, part local;
// (2) every segment under it local, nothing released, release off included; (3) deeper inputs on disk under a
// missing direct input. FileHolds is never waived. With a whole-file source the flag changes nothing. The record
// names the whole range; the abandoned segments stay local for log.release_after after the record, then are
// released (counted in released_under_file_loss). The lists are not kept: a crash between the record and the answer
// loses them, so preview first. lost_check with the flag returns what the call would, lists included, or its refusal;
// Reader::lost_check in another process lists them too, from its unsynced listing (Q-8011, Q-9510).
// The hold is measured on the engine clock at the call, which the call does not test for synchronisation: abandoning
// under an unsynchronised clock can shorten the hold once the clock is right (Q-8370).
// registry file holds an entry the start lacks: then it refuses RegistryMissing (Q-7855, Q-7951). A missing file refuses (Q-7856). The damage stays in health for that process run only (Q-7857).
// LossReport.first and .last of a file recorded lost are the file's first and last entry.
pub async fn acknowledge_manifest_rebuild(&self, epoch: u64) -> Result<(), WriteError>;   // the rebuild record's epoch; spec §7 Manifest
pub fn settle(&self) -> Result<(), SettleError>;           // Store only; blocking, the summary tree brought up to date now (Q-3450, Q-3506)
pub struct ClockJump { pub at: Timestamp, pub by: Span }
pub struct Stats { pub ingest: IngestStats, pub log: LogStats, pub disk: DiskStats, pub clock: ClockStats,
                   pub delivery: DeliveryStats, pub maintenance: MaintenanceStats }
// DiskStats { free, paths: Vec<PathStats> /* empty with the model backend or no free-space source */ }
// PathStats { kind: PathKind, free, total /* 0 unknown */, used: Option<f64>, store_bytes /* the log's bytes */,
//             growth_per_day: Option<u64>, growth_last_24h, days_left: Option<f32>, same_device_as_hot: Option<bool> }
// IngestStats { queue_depth, waiting: Option<Wait>, waiting_calls, waited: Duration, waits /* by reason */, batches, syncs, commit_latency: Latency { p50, p99, max },
//               sync_holds, sync_hold_time: Duration /* batch syncs held by the sync budget, spec §3 Group commit, Q-3230 */,
//               slow_path /* readings the duplicate rule read from the local log, spec §2.4 */,
//               start_whole /* the start read the log whole into memory, Q-752 */,
//               start_seeded /* the start continued from the registry file and the series directory, spec §3 Order of a start */,
//               start_scanning /* its scan of the log below the seed for damage still runs, Q-1115 */,
//               positions_above_seed: u64 /* positions between the last start's seed and the end of its log, lost ones
//               and a recovery entry's own included: an upper bound on what it replayed; 0 with none, Q-12716 */ }
// LogStats { /* comes later: acknowledged: Position, */ durable: Position, mark_synced: Position, mark_sync: MarkSyncMode /* Interval | EveryCommit { reason } */,
//            open_file_id, sealed_segments, bytes, sync_interval: Duration, sync_time: Option<Duration>,
//            manifest_rebuilds, orphaned_label_entries /* not built, spec §2.1 Labels */ }
// ClockStats { jumps, last: Option<ClockJump> /* the model backend's only, Q-13032 */ }
// DeliveryStats { refresh_errors /* reads of the log that failed, tried again */, corruptions /* invalid regions the
//               delivery reader passed over */, slow_path /* reads of the log for facts outside the deliverer's recent
//               window */, unchecked /* deliveries flagged `unchecked` */, evaluations_unchecked /* condition
//               evaluations without every fact they rest on, delivered or not */, window_deferred /* of those, evaluations of a
//               window wider than 24 hours put off until the tree answers, Q-12926; a window put off for
//               more than 30 minutes together is `Reason::WindowDeferred` */, regions_unread /* damaged regions a
//               consumer's read of the log met beyond those the open passed over */, transitions_not_delivered
//               /* gate and condition transitions judged during a catch-up and not delivered, below */, gates_reseeded /* starts whose gates
//               were rebuilt from history */, transitions_not_replayed /* resumes beyond `conditions.replay_max` or
//               from a checkpoint in a released segment */, checkpoint_mismatch /* checkpoint instances dropped or gates
//               reseeded at a resume */, gate_errors /* gate judgements rebuilt after a failed read */, instances_refused
//               /* series a full `Each` refused, Q-1143 */, window_folds, window_units, window_bytes /* window folds held, funnels' and gates' */, window_reopens
//               /* reads of the deliverer's facts by funnel window evaluations (Q-9852) */, window_shed /* folds shed to stay within
//               `limits.window_memory` */ }
// MaintenanceStats { work_time: Duration, bytes_read, bytes_written /* the chunk job's file bytes; manifest records are
//               not counted, Q-4083 */, runs, failed_runs, rows_compacted, chunk_bytes, lag: Duration, longest_step:
//               Duration, longest_merge: Duration /* no run starts meanwhile, Q-12872 */, creation_waits: Waits,
//               seal_waits: Waits /* the commit path's waits on a maintenance step */, repairs_failed,
//               repair_error: Option<String> /* quarantined files whose repair failed in this process,
//               and why the last did, Q-7639 */, repairs_unavailable /* live quarantined files no repair can be formed
//               for, recounted at each plan, Q-7711 */, … /* the release statistics, spec §7 Release;
//               its `step_errors` is `release_errors` */ }
// Waits { count, total: Duration, longest: Duration }   /* over the most recent 65,536 */
//               (zero on the model backend)
// Stats also holds `scrub: ScrubStats`, the scheduled check of local files in this process (spec §8 Hashes):
// ScrubStats { pass_started, last_pass_completed: Option<Timestamp>, files_checked, bytes_checked, findings /* files
//               the check was first to mark: two mismatching reads, Q-11220 */, unreadable /* files whose last read
//               failed, read again with doubling waits; never marked */, transient /* segments a failed read or
//               the check named that a device read then found whole: nothing recorded, the found loss withdrawn,
//               Q-10420 */, unverified
//               /* matches read with the cache kept */, unlisted /* sealed local segments no record lists, which no
//               pass reads */, behind: Duration /* the next due time behind now */,
//               error: Option<String> /* the state file cannot be written: the check idles */ }
// Stats also holds `backup: BackupStats` (default before an attach passes and on the model backend; `attached` stays
// true to the end of the process) and `restore: RestoreStats`:
// BackupStats { attached, backed_up_through: Option<Position>, queued_files, queued_bytes, queued_records, uploaded_files,
//               uploaded_bytes, retries, check: BucketCheckStats }; backed_up_through passes a released segment whose
//               object was judged lost while uploaded compacted files hold its positions; a restore installs log
//               segments only, so it still records those positions lost (Q-13558)
// BucketCheckStats { pass_started, last_pass_completed: Option<Timestamp> /* kept across restarts */, objects_checked /* copies
//               the latest pass found listed */, lookups, lost, corrupted /* copies this check judged so in
//               this process; not one an upload found under the key of a file judged lost, Q-12777 */, sampled, sampled_bytes,
//               superseded, ahead /* listed objects of an earlier restatement or a retired file, and of a
//               later restatement than any record gives; counts only, Q-12782 */, error: Option<String> /* why the last
//               step failed; it never counts as a stalled backup */ }
// RestoreStats { report: Option<RestoreReport> /* as Store::restore returned it, with drill, generation and
//               restored_end; None in a store no restore made, Q-13038, Q-13559 */ }
// queued_files and queued_bytes count every file with no copy: those the manifest lists and the sealed log segments it
// does not list yet, a damaged one included, also while the sink fails (Q-13029, Q-13230). BackupStalled gives the same
// count. queued_records is as of the last upload step
pub fn series_stats(&self, id: SeriesId) -> Option<SeriesStats>;   // recorded, duplicates_dropped, duplicates_unchecked,
                                                                   // refused (per Refusal), outranked_on_arrival, late, future,
                                                                   // absent_supplied, latest_t, counter_regressions /* the
                                                                   // model backend's only */ (Q-13234)
pub fn consumer_stats(&self, name: &str) -> Option<ConsumerStats>;
// ConsumerStats { cursor: Position, cursor_age: Option<Duration>, catching_up, funnels (in force), unconfirmed }
// unconfirmed: deliveries handed out and not confirmed; at `limits.consumer_queue` no more come
// cursor_age: the time since the commit of the first batch the consumer has not confirmed: the one that holds its first
// delivery queued or unconfirmed, the one the cursor is inside included. Zero with none, so neither idle time before a
// batch nor batches that hold nothing for the consumer count. While it catches up what it will be sent is not known, and
// a resync stands for every position since the cursor: then the first batch above the cursor counts, whatever it holds.
// A batch the deliverer has not taken yet counts too. None while the consumer has no cursor, and when that batch cannot
// be found in the local log (released or lost). No health reason names a consumer that is behind (Q-13033, Q-13233,
// Q-13679)
let facts = store.export_orphaned(range)?;     // orphaned facts (spec §2.1), for re-ingest
```
- When a sealed segment cannot be opened and the compacted files cover it, keys in its range are checked against
  the compacted files and the log above it, as after a release. Here `duplicates_unchecked` counts only keys whose range
  neither the log nor a compacted file could answer: at a seeded start over an unopenable sealed segment no compacted
  file covers (Q-11880).
- A loss's identity is the first position of its range when it was first reported; a `PossibleLoss` has its
  recovery entry's position, and the gap before that entry is a `DataLost` with cause `TruncatedTail`. Reports are read from the
  manifest and the recovery entries at every start. A loss found while the store is open, by a read of that process,
  or by a start that could not write, is reported at once with `recorded` false, and is the same loss, recorded,
  after the next start that can write (spec §3 Recovery rule 2, Q-200); one found next to or over a reported loss
  grows that loss under its identity, `recorded` false and not acknowledged until a record and a new acknowledgement
  cover its whole range. One over two or more losses is one loss under the lowest of their identities, recorded or
  not (Q-940, Q-1102); a loss folded in that has a record stays listed in its `absorbed`, whatever the order of the
  finds, and a range found with no record names none there. Acknowledgements and closing records
  of every identity folded into a loss close it while together they cover its whole range, and each such identity
  keeps its own corruption in the repeated-corruption count (Q-1108). `acknowledge_losses` names a loss by its
  `identity`; an identity in `absorbed` acknowledges nothing, and ends no stage in `repair_done` (Q-13713). A file
  recorded lost over a loss's range grows that loss under its identity, which may then lie above `first` (Q-13109);
  `CorruptionReport::loss` always names a reported identity. When the loss reports cannot be read (the
  mark or the manifest unreadable), `losses()` returns those the process already holds and health is at least
  `Degraded` with `LossesUnknown`, never `Ok` (spec §11 Health, Q-201). A sealed segment that disappears with no
  manifest record naming its removal fails the next call of a reader that had read from it, and every later one until
  the loss of every position it held is recorded, or the store, or the reader process, is restarted
  (`LossesUnknown` for `losses()` and `health()` at every poll, `NotAvailable` for every query; Q-951, Q-13254). A
  reader that had not, a reader process opened later and the next start pass over it. What it held that nothing else
  holds is a `DataLost` once two looks at the device at least 10 s apart agree that it is gone (Q-13018); until that
  loss is recorded, a query that reaches the log is `NotAvailable`, whatever its series and times (Q-13020). The store's loss watch passes over such a
  segment when it lies wholly at or below the compacted mark, whose files serve it (Q-11333); so does a reader that
  had read from it, the store's own included, at its next call: its queries read every fact and live state is as
  before the removal, and `health()` does not say `LossesUnknown` for it (Q-11596, Q-11661, Q-11662, Q-11920). A
  start that reads the kept log whole passes over it as over a sealed segment it cannot open, with health
  `segment_unreadable`, and a replay of a fact it held is a duplicate (spec §3 Recovery, Q-11660, Q-11922); such a start writes no series
  directory, so later starts read the kept log whole until a release takes the gap below it (Q-12175). A
  `DataLost` holds health `Degraded` until it is closed (spec §8
  Self-repair): restored in full from a copy, its re-send stage ended (`repair_done`, `repair.resend_wait`), or by
  `acknowledge_losses`, which with `repair.acknowledge = Manual` is the only way once the re-send stage has ended.
  Log damage at positions a live compacted file holds is no data loss: reads return the compacted copy, `losses()`,
  `health()` and a reader process leave those positions out of every `DataLost` (a report served whole is not listed),
  and a replay of one of its readings is a duplicate, checked and delivered as any other, also after a restart; a
  recorded lost range stays recorded, and a served loss is acknowledged by the identity `LossOpen` names (Q-10445 to
  Q-10447, Q-11121, Q-11330, Q-11331). After a power loss a start can find a range wider than the damage reaching
  above the compacted mark: its `DataLost` lists, `recorded` false, until the segment holding the range's top seals
  and is compacted (`log.seal_interval` or longer, across restarts), then leaves the list without being closed
  (Q-11598). A
  `PossibleLoss` is listed by `losses()`, counted, never degrades, has no state and needs no acknowledgement (spec §8
  Acknowledging a loss, §11 Health). `acknowledge_losses`, `acknowledge_corruptions` and `repair_done` are refused
  while read-only and in a drill; `repair_done` of a loss not awaiting re-send writes nothing. Re-sent readings go
  through `emit` and take new positions. `attention()` lists what needs a person (spec §8 Self-repair, Attention):
  each corruption until it is seen, repaired or not, repeated corruption, a fault and a failed or stalled backup. A
  corruption's alert never changes `Health`; repeated corruption is also `Reason::StorageSuspect`, degraded, while
  `repair.suspect_after` is crossed (Q-247). `acknowledge_losses` does not close a loss in stage 1 (Q-248). `acknowledge_losses` also marks as seen the corruption each loss came from; for a loss recorded from
  a listed segment that is the segment's finding, which alerts for both (Q-12744). A corrupt manifest record with
  no copy is rebuilt from the local files, unless rows could be dropped that only the lost record accounts for. A listed
  segment that is damaged is the ordinary case (Q-12745): the open fails with `CorruptBesideDamaged { file, segment,
  lost_whole }`, changes nothing, and names the segment. Two steps open the store. Put the segment's bytes back from a
  copy; or, where `lost_whole` says that recorded losses hold every position of the segment, move its file out of `log/`,
  and the losses stay listed. A segment that is gone altogether refuses with `Corrupt { file }` naming `MANIFEST`: put its
  file back. A last record that is only torn is dropped, and the store opens (Q-13861). A rebuild is reported as `ManifestRebuilt` until `acknowledge_manifest_rebuild`,
  which is refused while read-only and in a drill as `acknowledge_losses` is, and whose torn acknowledgement record is
  given again as for `acknowledge_losses` (spec §7 Manifest). An epoch no rebuild record has is a no-op (Q-8298); a
  second acknowledgement writes nothing. With no copy source configured a rebuild at a writer's open is final, and no
  `manifest.rebuild_wait` key exists yet (Q-8272).
  Not built: asking deep for a copy before a rebuild, and `manifest.rebuild_wait`. As designed, while deep cannot be reached to tell whether a copy exists, the store is read-only for
  `manifest.rebuild_wait`, counted from each start once deep has been asked and failed. When the wait ends, or deep
  answers first, the store leaves `ReadOnly` by itself, the one fault that ends without a restart (it comes from no
  failed write). After the wait the manifest is rebuilt provisionally (`ManifestRebuilt { provisional: true }`), all
  uploads, evictions and removals are held until deep answers, and `acknowledge_manifest_rebuild` is refused with
  `WriteError::NotFinal` until the rebuild is final (spec §7 Manifest). A corrupt restore record with no copy keeps it read-only.
  `settle` runs the summary tree's pending work at full speed, without the pacing that keeps it from the commit path,
  until the tree's checkpoint is at the durable cut read when the call began and its backfill covers every quarter-hour,
  then returns; paced maintenance resumes
  (Q-3450). It is blocking, like Reader calls: it runs on the calling thread, an asynchronous caller runs it on its
  blocking pool, and nothing cancels it before it returns (Q-3506). It takes a core while it runs, and writes nothing paced maintenance would not write.
  Writes made during the call are left to the next checkpoint or call. A call while another runs waits for it and
  returns its failure; shutdown ends it with `Closed`; a failed start or checkpoint returns `Failed` and is retried by
  paced maintenance, reported as `TreeBehind` meanwhile. With the model backend or the tree off it returns at once. With
  `compaction.enabled` it first drives the chunk job on the calling thread until every segment sealed when the call
  began is compacted (a duplicate segment set aside at open is not one); it seals nothing early, and returns `Failed`
  with the job's cause when the job is stalled, held or out of room, or naming a segment that cannot be listed in
  this process (Q-3582, Q-4084, Q-4201).
  `LossCause::Unknown` is the cause of a loss that a manifest rebuild found again with no cause given by a valid
  record or recovery entry. Losses that a rebuild lists under their first missing position because no valid record
  names their identity are counted in the rebuild record.
  `durable` is the last synced position ("durable up to"). `acknowledged`, the last position acknowledged at either
  level, comes later with the `written` level (roadmap 5.5b) and will differ from `durable` only while flagged batches
  wait for their sync (spec §3 Commit); no such field exists yet. A recovery entry written while a series is at
  `Durability::Written` is a `PossibleLoss` (spec §3 Recovery rule 3; Q-251).
  `SealBlocked` lasts until the seal succeeds. `SegmentDamaged` names a sealed segment that no manifest record lists
  and that fails its checks (`format.md` A.9, Q-221 (c)): it lasts while the store runs, also once the segment is listed
  as it stands (spec §8 Corrupt block; Q-13842), and is raised again at each start until then; the positions no batch of it and no other file holds are a `DataLost` beside it, once
  recorded (Q-13018). A start reads no listed segment (Q-3643); the scheduled check (`scrub.period`) also
  raises `SegmentDamaged` for a listed segment two of its reads find damaged, until the store's examination of it
  decides (spec §8 Corrupt block). A listed segment that a quarantine record names keeps
  `SegmentDamaged`, across restarts and after its loss is acknowledged, until the segment is replaced, rebuilt in place (spec §8 Corrupt
  block; the rebuild's record ends it, with no restart) or released; one
  that undamaged compacted files hold in full raises it only on a store with a backup, whose upload leaves it out of the bucket for good (Q-10379, Q-13889), and is
  otherwise left to the release and to `attention` (Q-12736). The bytes of a recorded loss at the end of a segment
  whose trailer does not read run to the end of the file, an upper bound (Q-12739); after a rebuild `LossReport.bytes`
  still says how the damaged file was. The damaged file stays at `CorruptionReport.kept` until its corruption is seen,
  and `kvik verify` warns of it. A `kvik verify` between the rebuild's rename and its record reports the segment's
  hash and range as other than the manifest's; the record, by this run or the next start, ends that. The check also raises
  `SegmentUnreadable` for a listed segment whose reads keep failing, as below; the check keeps that retry in memory,
  so a restart forgets it until the pass reaches the segment again (Q-10493), and at once for one that is gone and that
  the uploads go on without (Q-13889). A failure to open or read such a segment is retried; once the wait
  between tries has reached its cap of 10 minutes, `SegmentUnreadable` names it until a read succeeds (Q-640).
  It also names a segment at a hole in the log that no record speaks for yet, beside `SegmentDamaged` where that is
  raised too, until the records do (Q-13018).
  `StrayFile` names a file under `log/` that is no part of the log (`format.md` A.12), one reason a file: an identical
  copy of a segment under a further name, a file under the name of a segment not sealed yet, or, as
  `log/<name>.kvl.aside-<n>`, a file a seal found under its segment's name, or a release under a released segment's,
  and moved out of the way (Q-13836, Q-13690). A file under a released segment's name that is not that segment is one
  too. The
  store passes over it and never deletes it: remove the file by hand. A start and each later look at the whole log
  directory (a seal's listing, a settle, the scheduled check's hourly count) set the reasons, so a copy put or removed
  while the store runs shows at the next of them; a `Reader`'s health does not name strays (Q-13694). It also names a segment that has stopped the delivery
  reader or a consumer's catch-up for a minute, until one goes past it. `Other` degrades
  health with a reason from the log that this version of the interface does not name, so none is dropped (Q-221 (d)). A mark synced at every commit (no boot identity, or configured) is
  reported in `LogStats`, not as a health reason, so a platform without a boot identity is not degraded for ever.
  `LogStats.sync_interval` is the batch-sync interval in force and `sync_time` the batch-sync duration estimate it
  follows, the least of the latest eight batch syncs (`None` before the first batch sync after a start; Q-712,
  Q-3230); the model backend, which does not sync, reports zero and `None`. `IngestStats.sync_holds` counts the times
  readings were queued with no log sync in flight while the sync budget held no sync, and `sync_hold_time` is the
  total time those holds lasted, each from the writer's first turn that found it to the turn that took its readings
  (a hold in progress is not yet counted in the time); both are zero with the model backend.
- `Stats.delivery` counts what the store's delivery reader met taking the committed log: failed reads of the log,
  tried again at the next one (`refresh_errors`), invalid regions below the durable mark it passed over
  (`corruptions`), and reads of the local log for facts outside its recent window (`slow_path`). An `emit` returns
  without reading its batch back; the `kvik-deliver` thread reads it shortly after (within about a second while no consumer is known, Q-1490, Q-1610;
  meanwhile the thread sleeps through commits, woken by a seal, a fault, a consumer taken, shutdown or once a second, Q-3270),
  or the next call that takes batches, as of the emit's acknowledgement (Q-1119). The timers an emit finds due run then too, at the position they would have had before it (Q-13317). These counts may then lag an emit's return, and
  `refresh_errors` counts the failed reads, not the calls (Q-706).
- Clock jumps are a statistic, not a health reason: their number and the size of the last. The durable backend does not
  measure them yet and leaves `ClockStats` at its default (Q-13032).
- Every refusal, drop, repeat and delay the specification says is counted appears here. Statistics include, per
  store, the gate counts of `DeliveryStats` and `transitions_not_delivered`: the transitions of gates and conditions
  judged while their consumer was behind or its queue full, and not delivered (spec §4 Overflow), one total and not a
  count per funnel (Q-13232). A condition's last skipped transition is counted once the consumer has re-attached
  without being sent its state, so none is counted both delivered and skipped, and one still held back is not counted.
  Not built, so not in the interface (the structs and enums are non-exhaustive, so each can be added): the count of
  orphaned facts, per funnel the evaluations skipped during a restore for lack of local detail (spec §6 Conditions),
  and restore progress (files and bytes remaining; what a caller sees of a restore in this version is under Backup and
  restore), which is not a health condition (spec §8 Restore). Health reasons to come with their roadmap items: a
  tzdata change with both versions and the days rebuilt, and reasons for a consumer.

## Backup and restore
```rust
pub type SinkFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SinkError>> + Send + 'a>>;
pub trait BackupSink: Send + Sync {                                 // object-safe: `dyn BackupSink` works
    fn put<'a>(&'a self, key: &'a str, bytes: Arc<[u8]>, sha256: [u8; 32]) -> SinkFuture<'a, Stored>;
    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>>;    // reported size and hash
    fn get<'a>(&'a self, key: &'a str, range: Option<Range<u64>>) -> SinkFuture<'a, Vec<u8>>;
    fn list<'a>(&'a self, prefix: &'a str, start_after: Option<&'a str>) -> SinkFuture<'a, ListPage>;
}
pub struct Stored { pub size: u64, pub sha256: [u8; 32] }           // as the bucket reports it
pub struct ListPage { pub keys: Vec<String>, pub more: bool }       // ascending; ask again after the last key
pub enum SinkError { Exists { key }, NotFound { key }, HashMismatch { key }, ChecksumMissing { key },
                     InvalidRange { key }, TooLarge { size, limit }, Busy { queued }, Transient { reason }, Failed { reason } }
pub struct Verified { .. }       // Verified::check(sink, key, &expected).await: the bucket reported `expected`
store.attach_backup(sink, Encryption::Key(key)).await?;           // S: BackupSink + 'static: the sink moves to the kvik-backup thread
let report: RestoreReport = Store::restore(dir, sink, Encryption::Key(key), RestoreMode::Full).await?;
let report = Store::restore_in(dir, sink, Encryption::Key(key), RestoreMode::Drill, env).await?;  // on `env`'s file system and clocks
// Both take `impl Into<RestoreOptions>`: a mode alone, or with a store id for a bucket that holds several stores
let report = Store::restore(dir, sink, Encryption::Key(key), RestoreOptions::new(RestoreMode::Drill).store_id(id)).await?;
pub struct RestoreOptions { pub mode: RestoreMode, pub store_id: Option<[u8; 16]> }   // non-exhaustive; new(mode), From<RestoreMode>
pub enum RestoreMode { Full /* default */, Drill }   // not Copy
pub struct RestoreReport { pub store_id: [u8; 16], pub drill: bool, pub generation: u32, pub source_generation: u32, pub restored_end: Position,
    pub last_commit: Option<Timestamp>, pub claims_passed_over: u32, pub marker_fallback: Option<MarkerFallback>, pub unnamed_files: u64,
    pub lost: Vec<RestoreLoss> }   // non-exhaustive
pub struct RestoreLoss { pub file_id: u64, pub first: Position, pub last: Position }   // non-exhaustive
pub struct MarkerFallback { pub generation: u32, pub used: u64, pub passed_over: u64 }   // non-exhaustive
pub enum BackupError { NotSupportedYet { what }, Sink(SinkError), Refused(BackupRefusal), WrongKey, NotEmpty, InService { generation: u32 }, InsideStore { store: PathBuf }, NoStore,
    SeveralStores { store_ids: Vec<[u8; 16]> }, Superseded { generation: u32 }, AlreadyAttached, RestoreFailed { file_id: u64, reason: String }, Drill, ReadOnly(Fault), Rebuild { cause },
    BrokenChain { generation: u32, epoch: u64 }, Marker { generation: u32, reason: String }, Io { op, path, kind }, Locked }
let facts = store.export_set_aside(range)?;   // set-aside facts, each with its series name, for re-ingest; empty on the model backend
store.rebuild(Rebuild::Derived).await?;       // recompute every summary tree from facts; runs on the calling thread
```
`rebuild(Derived)` changes no fact and no manifest record (I-12). It writes `REBUILD` (`format.md` A.12), marks every
series, waits for the tree job as `settle` does, then removes the marker; meanwhile queries answer as for a dirty
series, from facts. Interrupted, the next start finds the marker, takes the unseeded path and rebuilds again; the
first `settle` that drains the tree removes it; a store with no tree job (tree off, or read-only from the start) keeps
it and the debt. A rebuild mark whose entry's outcome is unknown does not hold `settle`. With the tree off `rebuild` is
refused with `BackupError::Rebuild`, no marker written. `kvik verify` lists `REBUILD` without a warning. It opens the
store with the default configuration, whatever the owning process uses. A read-only store refuses it with `BackupError::ReadOnly`; a failure
of the marker or the tree job is `BackupError::Rebuild` and leaves the store as it was or the marker for the next
start. On the model backend it does nothing. The CLI's `kvik rebuild` opens the store as its writer (so it fails
while another writer runs), rebuilds and shuts down.
Once it returns, or once `Store::settle` ends a rebuild owed from a start, the writer's own reader reads the rebuilt trees; a reader
opened with `Reader::open`, in this process or another, may serve the trees from before it for up to a second (Q-9181, Q-9350, Q-9351).
The sink has no delete. Settled with roadmap 8.2, under the stable-shapes and runtime-neutral principles (std types
only, boxed `Send` futures):
- **No overwrite.** `put` creates an object only where the key is absent. An existing object with the same size and
  reported SHA-256 makes it succeed (an upload repeated after a lost reply or a restart). Other content is
  `SinkError::Exists` only when no attempt of this call can have reached the bucket; after an attempt that may have
  landed (a lost reply, a lost connection, a server error), other content is `HashMismatch`, as the sink cannot tell
  its own upload stored damaged from another writer's object. This is the create-if-absent of generation claims
  (spec §8 Generations): a claim whose `put` fails with `HashMismatch` after such an attempt may or may not be this
  restore's, so a restore treats it as possibly lost, not as corruption: it claims the next generation when `stat`
  then reports a marker, and tries the same generation again (at most 3 tries) when none is stored, so no unclaimed
  gap is left below its claim (Q-305).
- **Restated objects.** A log segment rebuilt in place goes up under a new key that names its restatement
  (`format.md` A.17), so no key is ever put with two contents. The object under the earlier key stays in the bucket
  for good: the engine never removes it, and a restore from records older than the rebuild reads it. Other content
  already under a restated key needs a lost record or a second writer; uploads stop with `BackupStalled`, an
  operator's case as for other content under any key (Q-10991).
- **Hashes.** `put` sends the SHA-256 with a single-part upload, and the bucket must reject a mismatch
  (`HashMismatch`); the returned `Stored` is what the bucket reports when asked after the upload, and `put` fails
  with `HashMismatch` where it differs (spec §8 Hashes). An object above the single-part limit is `TooLarge`. A whole
  `get` whose body has its declared length but does not match the SHA-256 the bucket reports is `HashMismatch`, which
  the sink does not retry; whether to fetch the object again is Q-82. The sampled download reports it as
  `VerifyError::Content`. Without a declared length such a mismatch is `Transient`. An object for which the bucket
  reports no SHA-256 is `ChecksumMissing` from `stat`, `put` and a whole `get`, which is not retried (Q-12791).
- **Ranges** are half-open; an empty range within the object returns no bytes; one past its end is `InvalidRange`.
- **Listings** are paged and may lag behind writes on some buckets: absence from a listing proves nothing, and `put`
  alone decides whether a key is taken.
- `Transient` faults (timeouts, lost connections, server errors, throttling, downloads cut short) and `Busy` (the
  sink's queue is full) may be retried; a `put` that failed this way may have stored the object, and repeating it
  is safe. `BackupError::Sink` carries a `SinkError`.
- **Restore.** A restore finds the store id by listing the bucket (keys start at the store id; there is no key
  prefix) and fails with `NoStore` on none and `SeveralStores` on more than one, whose text gives the ids in
  hexadecimal, at most 8, and the count of the rest. With `RestoreOptions::store_id` it restores that store and does
  not list the bucket for others; `NoStore` then means that the bucket holds no `STORE` under that id, and an unfinished
  restore of another store id in the directory is `RestoreFailed`. `attach_backup` refuses such a bucket all the same
  (Q-13175). An object that does not open or decode fails the restore with its
  key in the reason (`RestoreError::Envelope { key, source }`, `Record { key, source }`, and
  `Object { key, source }` for one larger than the sink reads, reported as
  `RestoreFailed { file_id: 0, reason }`; Q-13039), but for a marker, which is passed over, and a file, which is judged
  lost. A full restore probes the bucket before it claims and refuses one without conditional writes or checksum
  checks as `Refused` (`NoConditionalWrites`, `NoChecksums`; Q-214); a drill does not probe. A source generation that
  begins with a restore record this version does not read also fails it before it claims (`Record`; Q-13541). One
  whose restore record is not all there and that has no marker is an unfinished restore and is passed over (Q-13745). A
  backup that lists more log segments than a manifest holds fails as `RestoreFailed` with both sizes in the reason,
  after the claim (`RecordTooLarge`; Q-13746). An unfinished restore is resumed by calling `Store::restore` again (Q-164 (c)). `Store::restore` creates the directory
  when absent and holds its `LOCK` for the whole call (a second restore of it fails `Locked`, an open of it
  `OpenError::Locked`); `LOCK` alone does not make the directory `NotEmpty`. It returns once every file of the
  record's fetch set is installed or recorded lost and the generation's first mark is written, in every mode; a call
  cut short before the mark is finished by calling again, and a restore that is complete answers the same again. For a
  full restore both hold until its store is first opened for writing; from then on the call fails `InService`, sends
  no request and changes nothing, as the directory holds facts of its own: restore into a new one. A drill's store
  takes no writes, so a drill can always be run again. A transient sink fault is retried for as long as it lasts. A
  directory holding a restore of the other mode is `RestoreFailed { file_id: 0, .. }` naming both modes (Q-8175).
  `WrongKey` comes before any file is fetched. `NotEmpty`: the directory holds files and no restore record; it leaves
  no `LOCK` there. `InsideStore`: a directory above the one given, by its path as written, holds a `STORE` file;
  nothing is created (Q-13560). `Superseded`: another restore claimed a higher generation. `Drill`: the call is
  refused in a drill's store.
- **A restore's progress** cannot be seen through this interface. `Store::restore` returns only when it has ended, and
  an open of the directory meanwhile is `OpenError::Locked`. Once the restore record is written, an open after a call
  that was cut short gives `OpenError::RestoreUnfinished { files_left }`, the files neither installed nor recorded lost;
  calling `Store::restore` again resumes (Q-12990). Before that, as after a `WrongKey`, the directory is
  `OpenError::NotAStore`, and an open with `create_if_missing` makes a new, empty store there, into which the restore is
  then refused as `NotEmpty`: call `Store::restore` again first.
- **What a restore restored** (Q-13038). `Store::restore` returns a `RestoreReport`, and `Stats.restore.report` holds the
  same for a store opened from the directory, also after a restore cut short and resumed: the store id, whether it was a
  drill, the generation restored into and the one whose records were read, the restored end, and `last_commit`, the
  commit time of the last fact restored. That is read from the last sealed log segment up to the restored end which is
  in the directory, so a segment recorded lost gives way to the one before it, and it is `None` when none is there or that one cannot be read
  (Q-13171). `claims_passed_over` counts the generations between the two that are taken and hold no
  records. `marker_fallback` says that the latest last-uploaded markers could not be read, how many, and which one was
  checked in their place; `unnamed_files` counts the files of the generation read that no record names and the restore
  left out (Q-613). `lost` holds one range for each log segment the bucket no longer holds, or holds damaged, in log
  order: their facts are not in the restored store. It is what this restore lost: a loss the source had recorded, or one
  the restored store records later, is in `losses()` and not here (Q-13549). Freshness is not authenticated: a bucket
  put back to an earlier state restores that state, with nothing in the bucket to tell, so compare `last_commit` with
  the time expected (`SECURITY.md`).
- **A drill's store.** `Store::open` of a directory a drill restored opens it read-only, with no log writer: reads
  go through a reader of the directory and serve the restored log up to its restored end; `Stats.restore.report`
  has `drill` set, with the generation and restored end. Every write is refused and writes nothing: `emit`, `emit_with`
  and `try_emit` with `EmitError::ReadOnly(Fault::Drill)`; `tick` and the acknowledgements with
  `WriteError::ReadOnly(Fault::Drill)`; the series calls with `DefineError::Write`, `consumer` with
  `ConsumerError::Write` and `record_file_lost` with `RecordLostError::Write` of that error; `attach_backup` and
  `rebuild` with `BackupError::Drill`. `provisional` is `QueryError::NotAvailable`. The store holds `LOCK` until
  `shutdown`, which releases it; health is then `Closed` and reads go on. A corrupt manifest record ends the drill
  with `OpenError::Corrupt` and nothing is rebuilt (spec §7 Manifest). A restore record that cannot be read leaves the
  directory unknown as a drill's: the open refuses with `OpenError::Corrupt` where a valid record follows it, else
  with `OpenError::Io` (the log's start finds a generation it was not given), and no writer opens and no file changes
  (Q-10435). Either way run the drill again into an empty directory: into the same one it fails `RestoreFailed`.
  `series_stats` and `consumer_stats` are `None` (Q-10436), `settle` does nothing and `lost_check` answers as a
  reader's. A drill's store, like a reader, does not check `time_zone` against the zone in force. A generation whose records list empty while `stat` reports its restore record is a lagging listing, not a
  generation without records: the restore fails as `Sink(Transient)` and is retried (Q-304). So is a record missing
  from the listing that a later record names, or that lies within a few epochs after the last listed or the last
  read, when `stat` reports it (Q-611, Q-612). A drill of a live store, or a full restore while the source store
  still uploads, can see a record uploaded after its listing and is retried the same way; on a bucket whose listings
  lag longer than the time between two record uploads it never passes, so there a drill runs from a paused copy, a
  copy of the store's objects made while the store uploads nothing (spec §8 Restore drill, Q-612 (d)). `BrokenChain`: a record of the generation read names a predecessor the bucket does not report,
  or one no listing could hide (`format.md` A.17 Uploaded forms; `RestoreError::BrokenChain`, Q-611); a retry gives
  the same answer. The latest last-uploaded marker of the generation read (`format.md` A.17) is read before
  its records are listed (Q-614): `RestoreError::MarkerUnreached { generation, sequence, epoch }`, a record it names
  that the bucket does not report, unless `RestoreConfig::accept_earlier_state` (off by default; Q-962) restores what
  the bucket holds and names the missing records in `Prepared::earlier_state`; `MarkerMismatch { generation,
  sequence, marked, read }`, records read that end before those it names although both ends are listed;
  `MarkerUnreadable { generation, sequence, reason }`, no marker that opens, decodes and matches its key, or a latest
  readable one of a later version (a marker that cannot be read is passed over for the one before it, at one read each
  wherever its sequence lies (Q-13037), reported in `Prepared::marker_fallback`); `MarkerMissing { generation }`, a
  generation with records and no marker, unless
  `RestoreConfig::accept_unmarked` (off by default) restores it without the check. A record the marker names that
  the listing does not show and `stat` reports is `ListingIncomplete`, retried; on the tenth consecutive `prepare`
  of one driver that finds it so (`MARKER_LISTING_TRIES`), `MarkerNotListed { generation, epoch, tries }`. The
  bound counts calls, so the caller paces its retries. Each is reported by `Store::restore` as the additive
  `BackupError::Marker { generation, reason }`; the switches do not reach it yet (Q-961). The upload
  driver starts from the latest marker that can be read, passing over those that cannot as a restore does, and stops
  with `UploadError::MarkerVersion { sequence, version }` on a marker of a version it does not read met on the way.
  A full restore whose `prepare` fails after its claim, retried on the same driver, runs in the generation it claimed
  while no higher one is claimed; a new driver, or a new process, claims the next (Q-266).
- **Superseded writer.** The upload driver asks for the claim above its generation before each record upload, and
  reads one that is there; once a restore has claimed one, every step fails with `UploadError::Superseded { by }` and
  nothing more is uploaded, and the store is retired (spec §8 Generations; Q-265): health is `ReadOnly { cause: Fault::Superseded { generation },
  reasons }` with `Reason::Superseded { generation }` among the reasons, `emit`, `define_series`, consumer writes and `shutdown` are refused with that fault,
  the `kvik-backup` thread ends (`stats().backup` keeps its last figures) and compaction and the summary tree stop
  as after a disk fault. The state is not written down: after a restart the store takes ingest until
  `attach_backup` reads the claims, refuses `BackupError::Superseded` and retires the store again, and what it took
  in between is lost to the later generation as a disaster's tail is (Q-10243). Attach before ingest. A full
  restore retires the store it was taken from, also when the restore fails or its directory is discarded. Test a
  backup with a drill ([`drill.md`](drill.md)). Only a claim that opens under the store's key does this (Q-13036). With
  no such claim above, an
  object under a claim's key that is none fails each step with `UploadError::ForeignClaim { generation, key }`: health
  is `BackupStalled` at once with the key in its error, the store goes on taking ingest, and the uploads go on once the
  object is gone. The engine never removes it; a store restored by an earlier build put its claim unsealed (Q-13172).
  A record in the bucket that does not open or decode, or is larger than the sink reads, fails each step that meets it
  with `UploadError::Object { key, reason }`, and health has the key in the same way (Q-13168).
- **Diverged.** At the first step the upload driver checks that the store's directory and its bucket describe one
  history: no bucket record above the manifest's last, the bucket's records at and above its latest marker equal to
  the manifest's of the same epoch and none of them missing from it at or above its first epoch (a store put back
  and written to under a lease reaches past the marked record without it, Q-10611), and, for a store of generation 1
  or later, its own claim in the bucket. Otherwise
  every step fails with `UploadError::Diverged { epoch }` (0 for the claim) for the life of the process, with no
  further bucket call; a restore from the bucket is the way out (Q-10411, Q-10412). A copy-verified record above the
  bucket's records at the first step goes up only once this process has seen its object in the bucket (those at or
  below are not asked for); an absent object, or one of another size or hash, stalls uploads with
  `UploadError::Verify` (Q-10414). `Progress::marked_through` is the epoch of the latest marker followed by a claims
  read that found none (Q-10413).
- **Verified.** `Verified::check` is the only way to make a `Verified`: the bucket reported the expected size and
  SHA-256 when asked ("verified in another tier", spec §8 Hashes). It proves what the bucket reports, not the bytes,
  which the sampled download checks. On a store with a backup, releasing a log segment requires one (spec §7 Release).

The trait and its types are defined in the leaf crate `kvik-sink-api` and re-exported by `kvik` unchanged. The
S3-compatible implementation, its retries and timeouts, and an in-memory fake bucket with injected faults are in
the `kvik-sink` crate. The object keys, the uploaded forms, the claim marker and the encryption envelope are
`format.md` A.17 (Q-160, Q-162 settled).
- **Always encrypted.** `Encryption::Key` is the only mode; there is no unencrypted backup.
- **Refused buckets.** `attach_backup` probes the bucket (A.17) before its first upload, and a restore before it
  claims. A bucket that does not honour conditional writes, does not check or report SHA-256 checksums, holds keys
  of another store, or whose objects fail the key check, is refused: `BackupError::Refused(BackupRefusal)`, with
  `BackupRefusal { NoConditionalWrites, NoChecksums, OtherStore, WrongKey, ReleasedLog, BackupMissing, ForeignClaim
  { generation } }` (`BackupMissing`: the bucket holds no `STORE` while the manifest records a copy in it or a restore
  from it; `ForeignClaim`: the object under the claim key of a generation above the store's is not a claim of this
  store, Q-13173); a bucket holding a claim
  above the store's generation is refused `BackupError::Superseded` and retires the store (Superseded writer;
  format A.17, Q-10592); and health
  `Reason::BackupRefused` until an attach passes. There is no weaker mode. A bucket that stops reporting checksums
  after an attach is not refused: its uploads fail with `SinkError::ChecksumMissing`, are tried again, and health
  reports `BackupStalled` after `stall_after`.
- **Attaching.** `attach_backup` refuses, without touching the bucket, on the model backend (`NotSupportedYet`), a
  read-only store (`ReadOnly`), and a second call, also one made while the first is still probing
  (`AlreadyAttached`); a closed store answers `Io { op: "attach_backup", kind: NotConnected }` (Q-10346). It probes on
  the caller's future; a dropped future attaches nothing. It refuses `Refused(ReleasedLog)` when a log segment was
  released, is gone from the device and has no copy in the bucket: those positions cannot reach a bucket as log
  (Q-10240); export and re-ingest into a new store, or keep `log.release_after` unset until a backup is attached.
  Then uploads run on the store's `kvik-backup` thread until shutdown, which stops it and drops a `put` in flight.
  Ingest never waits on the sink. With `log.release_after` set, a sealed segment is released only once it and the
  compacted files holding its positions are uploaded, verified and marked (`spec.md` §7 Release (store with a backup));
  a stalled, superseded or diverged backup releases nothing, and a diverged one stalls at once. Sealed segments are
  listed for upload only while `compaction.enabled` is on, so with it off `attach_backup` refuses `NotSupportedYet`
  before touching the bucket (Q-10520). The last record goes up once a later one is written, so `queued_records` is 1
  at rest (Q-10521). A store whose manifest holds a copy or restore record is a store with a backup too, and releases
  nothing until this run's attach. Compacted files go up from `data/` as segments do (same hash check, envelope and key form), after
  every queued log segment; a publish record goes up once the files it names are copied. A file
  whose plaintext or sealed object is above `max_object` stalls uploads at once with `UploadError::TooLarge { file,
  size }` (Q-11442): log segments keep going up, but the restore point stops at the record that publishes the file for
  as long as it is live, and the stall, with its start, holds until a step finds nothing left to do (Q-11552). As
  records go up in order, after an outage `backed_up_through` waits until the segment queue has emptied once, though
  the segment objects are already in the bucket (Q-11551). A file that is damaged or missing here, or that the disk
  fails to read, is left behind and tried again while the files after it go up. Uploads then stall, with
  `UploadError::Unreadable { file, source }` or `LocalHash` as the error, which names the first such file, and no
  record that publishes or lists it goes up, so the restore point waits too. That ends when the file reads whole
  again, or, for a log segment that is missing or that a quarantine record names damaged, once recorded losses and sound
  compacted files together hold every position of it: it is then given up, the records go on without it,
  `backed_up_through` passes it, and health keeps naming it, a damaged one by `SegmentDamaged` and a missing one by
  `SegmentUnreadable`, until it is replaced, released or, a missing one, back. One upload's read that does not match is
  no finding (Q-10256): until the check's own read confirms it the segment stays queued, and with `scrub.period` off,
  where a read of its facts alone may confirm it, the stall lasts until then. A restore
  from the bucket goes on above such a segment, while a later one was copied, and names its positions in `lost` and as
  `data_lost` of the restored store (Q-13889). Only this version or a later one restores such a bucket whole: an earlier
  one restores up to the segment, reports that end and returns `Ok`, and one that opens the store uploads nothing past
  the segment. The release leaves the segment, and every later one while its file is
  still on disk, as they are: their local copies stay until a repair brings the segment back (Q-13890).
  A restore installs log segments only and the restored store compacts again; the source's
  compacted objects stay in the bucket, named by no record of the new generation (Q-11440).
  A restore reports a refused bucket as `RestoreError::Refused` (Q-214).
- **The check of the bucket** (spec §8 Hashes, Self-repair). Once per `scrub.period` the `kvik-backup` thread lists the
  store's files, looks up each copy the listing leaves out and downloads one object to verify it. What it costs the
  bucket: one list request per thousand objects, one lookup per missing object, repeated
  until `repair.lost_tries` of them span `repair.lost_over`, each with one of the store descriptor beside it, and one
  download a pass, so with the default period and segment size about 64 MiB a month at most, or one compacted file
  where that is larger. `backup.sample_download` off saves the download, `scrub.period` `None` all of it. A copy judged
  lost goes up again from the local file; one with other content does not, and alerts until the object is removed by
  hand (Q-12777). Either is an `Alert::Corruption` until it is seen, also once repaired, and holds the file's release
  until a new copy is recorded. A damaged local file with no recorded copy is asked for by its key at once, not at the
  next pass: until the bucket has answered, a loss of it waits for `acknowledge_losses`. It is asked for
  beside the uploads, and with `scrub.period` `None` too. A local file that fails its hash at an upload is read next
  by the local check (Q-10247). The check runs on while the uploads are stopped at one file: one that fails its hash,
  is too large or cannot be read, or whose key holds other content.
- **Repair from a copy** (spec §8 Self-repair, stage 1). The same thread brings back a compacted file found damaged,
  with `scrub.period` `None` too: one lookup at a time, backed off to one every 5 minutes, then one download and the
  swap. A store opened again repairs nothing from the bucket until the application attaches the
  backup again. The download is held in memory whole, as sent and as decrypted: measured, 2.0 times the file's size
  above what the sink itself holds, until the plaintext is checked, then once until it is written. While a file waits,
  its `CompactedFileDamaged` names what it waits for and how long recording it lost is still refused.

A Parquet export of one series' facts lives in the crate `kvik-export`, outside the core crate:
`export_series(&reader, id, &ExportOptions, writer)` for one file, `export_partitioned(&reader, id, &ExportOptions,
open)` for one file per UTC month under `site=<site>/area=<s1>/device=<s2>/metric=<s3>/month=<YYYY-MM>/`, the
series name's three segments (Q-670), and `export_partitioned_of(&reader, &ids, &ExportOptions, open)` for several
series' files from one read (Q-1131); all write `reader.store_id()` into every file. Its schema is export version
1 ([`export.md`](export.md), Q-190 to Q-197).

## Environment seams (accepted at gate 3.3)
```rust
pub struct Env { pub clock: Arc<dyn Clock>, pub fs: Arc<dyn Fs>, pub boot: Arc<dyn BootId>,
                 pub tz: Arc<dyn TzSource>, pub entropy: Arc<dyn Entropy> }       // Env::system()
// Test side of Fs: MemFs, in memory, with injected faults (fail_nth(FaultOp, ..)), an operation log (ops() -> Vec<MemOp>)
// and a call at each sync (set_sync_hook(Option<SyncHook>)) (Q-13686).
pub struct Monotonic(pub u64);       // ns from an origin fixed per process; never stored, never compared across processes
pub trait Clock: Send + Sync { fn wall(&self) -> Timestamp; fn monotonic(&self) -> Monotonic; fn synchronised(&self) -> bool; }
pub trait BootId: Send + Sync { fn current(&self) -> Option<[u8; 16]>; }
pub trait Entropy: Send + Sync { fn fill(&self, out: &mut [u8]); }               // store id, reader id, reset nonce
pub trait TzSource: Send + Sync { fn current(&self) -> Arc<dyn TzRelease>; }      // the host's release now
pub trait TzRelease: Send + Sync {
    fn version(&self) -> &str;                                                  // the release name
    fn canonical(&self, zone: &str) -> Option<String>;                          // resolves links; None = unknown
    fn offset_at(&self, zone: &str, t: Timestamp) -> Option<i32>;               // seconds east of UTC
    fn next_transition(&self, zone: &str, after: Timestamp) -> Option<Timestamp>;
}
pub enum OpenMode { Read, ReadWrite, CreateNew }
pub trait Fs: Send + Sync {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>>;
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>>;               // DirEntry { name: String, len: u64, is_dir: bool }
    fn read_names(&self, path: &Path) -> io::Result<Vec<String>>;              // provided: the names read_dir gives
    fn file_len(&self, path: &Path) -> io::Result<u64>;                         // provided: opens the file and asks its length
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;                 // replaces `to`
    fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()>;             // AlreadyExists where `to` is there, and nothing moves; by default a look for `to`, then rename (Q-13839)
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    fn sync_dir(&self, path: &Path) -> io::Result<()>;
    fn space(&self, path: &Path) -> io::Result<Space>;                         // Space { free, total }; Err = free space unknown, no mark applies; total 0 = unknown, low mark is disk_low_bytes
}
pub trait FsFile: Send + Sync {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;              // writes all of buf
    fn sync_data(&self) -> io::Result<()>;
    fn sync_all(&self) -> io::Result<()>;
    fn set_len(&self, len: u64) -> io::Result<()>;
    fn len(&self) -> io::Result<u64>;
    fn try_lock_exclusive(&self) -> io::Result<bool>;                           // false = held elsewhere
}
pub struct Space { pub free: u64, pub total: u64 }                              // bytes
pub struct FileIdentity { pub device: u64, pub inode: u64 }                     // what the provided FsFile::identity returns
```
- There is no memory mapping: every byte the engine persists passes a seam call, so the test file system can drop
  unsynced writes (the mark's included) at a simulated power loss and model Linux's failed writeback per page. It
  reports, per page, whether a sync wrote it, so that a test can assert that a rewrite reached the disk (spec §3
  Recovery rule 3, §7 Manifest).
- `Fs` also has provided methods. `read_names(path)` is the names `read_dir` gives, sorted, for a caller that needs no
  lengths; by default it asks `read_dir`, and a wrapper that changes names changes both (Q-13723). `file_len(path)` is
  a file's length, equal to the one `read_dir` gives; by default it opens the file for it, and a wrapper that changes
  lengths changes both (Q-12817). `hard_link(from, to)` gives a file a second name, and succeeds over a present `to`
  only when both names report one `FsFile::identity`; by default it refuses as `Unsupported`, and a store on a file
  system without it never repairs a damaged file from its copy: the finding stays, and health says why (Q-10581). A
  wrapper around another `Fs` forwards it, and `device`, or loses them. `FsFile::try_lock_shared`, by default refused as
  `Unsupported`, is how `kvik health` looks at the writer's lock (Q-13674).
- `StdFs::open` opens regular files only. A file inside a store that is a link (on Unix), a pipe, a device or a
  directory gives an `io::Error` of kind `InvalidInput` that names it, "MARK: not a regular file", which the open or
  the read reports as any other I/O error; what a link leads to is neither read nor written. A store directory that is
  itself a link is followed, as is a link to a directory inside it (`format.md` A.13, Q-13040, Q-13156).
- **Modes (Unix).** `StdFs`, and so `Env::system()`, creates a new store's files 0600 and directories 0700, a
  restore's into a new directory included, so a store is private to its account whatever the umask allows. In a store
  that exists the new files follow its `STORE` file: where that lets in more than its owner they take its mode, whatever
  the umask, those the `kvik` command makes included, and otherwise they are private (Q-13157). An existing file or
  directory keeps its mode. To make an older store private, stop its writer and take the others' access from every file
  and directory (`chmod -R go= <dir>`): the files made later follow `STORE`. A reader that meets a file it may not read
  reports `Io` with that file. For a store read under another
  account, `Env::shared_files(self) -> Env` puts `SharedFs` in `fs`, which leaves the modes to the process's umask. Set
  on a store that is private already, it reaches only the files made from then on: the older ones, `STORE` and the
  directories need a `chmod`, as does a store restored without it. Under it a reader must still be able to write its
  lease in `leases/`, which a umask of 022 does not allow another account. An `Fs` that wraps another forwards
  `of_store`, or its files take the modes of the `Fs` it wraps. Set `shared_files`
  on the writer (`StoreConfig::env`, or the `Env` of `Store::restore_in`) **and** on every reader
  (`ReaderConfig::env`), since the writer reads each reader's lease: one it cannot read holds every file until it
  expires, and is then removed. Windows gives new files their directory's access rules under either (Q-13041).
- `TzSource::current` returns one release as a whole, so a computation never mixes two releases. The writer calls
  it at open only in this version, as a reader does (spec §5.7): a long-lived `Store` or
  `Reader` sees a host tzdata update only when it is opened again (accepted).
- `Clock::synchronised` has no portable source without unsafe code: the system clock reports `true` unless the
  application supplies a probe (`SystemClock::with_sync_probe(impl Fn() -> bool)`); an accepted limit, documented.
- The test implementations inject crashes at every write and sync, failed syncs, a full disk, clock jumps, a
  changed boot identity and a changed tzdata release. The engine is tested against the reference model through these
  seams.

## Not in v1
A network server, SQL in the engine (the optional crate `kvik-sql` provides it; its README), multi-writer access, clustering, percentiles, conditions over several series, interval
readings whose length is not fixed, decimal series, partial restore (the last two and local days and months come
[after 1.0](roadmap.md#after-10)), a view as of an issue
time (`changed_at`), forecast-accuracy operators (computed by the reader from `View::History`), and any form of
deletion.
