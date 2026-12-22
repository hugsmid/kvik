//! Configuration (`docs/api.md` Opening, Configuration). Every default is the
//! specification's. The structs are `#[non_exhaustive]`: build them with
//! `default()` or `new` and set fields.

use std::path::PathBuf;
use std::time::Duration;

use crate::env::Env;
use crate::error::OpenError;

/// Which implementation stands behind a [`Store`](crate::Store) or a
/// [`Reader`](crate::Reader).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Backend {
    /// The durable log engine (the default): every write goes through the
    /// log in the store directory, on the file system of
    /// [`Env::fs`](crate::env::Env). It does not support everything yet;
    /// the crate `README.md` lists what returns `NotSupportedYet`.
    #[default]
    Durable,
    /// The executable reference model: in memory, not durable, complete. The
    /// directory only names the store within the process.
    Model,
}

/// The default query slot count (Q-10130).
pub(crate) const DEFAULT_QUERY_SLOTS: u32 = 4;
/// The most query slots a store or reader may have.
pub(crate) const MAX_QUERY_SLOTS: u32 = 1_024;
/// The most `limits.max_consumers` may be (Q-13445).
const MAX_CONSUMERS: usize = 65_536;

/// Whether `d` is over `i64::MAX` ns, which no time or sum of times holds.
fn no_time(d: Duration) -> bool {
    i64::try_from(d.as_nanos()).is_err()
}

/// Configuration of [`Store::open`](crate::Store::open).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct StoreConfig {
    /// The store directory. The model backend writes nothing to it: it only
    /// names the in-memory store within the process.
    pub dir: PathBuf,
    /// The backend (default [`Backend::Durable`]).
    pub backend: Backend,
    /// The site zone at creation, an IANA name; at every later open it must
    /// equal the zone in force (changed with
    /// [`Store::set_site_zone`](crate::Store::set_site_zone)).
    pub time_zone: String,
    /// Create the store if the directory holds none (default off).
    pub create_if_missing: bool,
    /// Log configuration.
    pub log: LogConfig,
    /// Queue sizes, ceilings and disk marks.
    pub limits: Limits,
    /// Tier configuration.
    pub tiers: TierConfig,
    /// Gates' resume (spec §6 Gates, Resume).
    pub conditions: ConditionsConfig,
    /// The summary tree (default on).
    pub tree: TreeConfig,
    /// The chunk job (default off).
    pub compaction: CompactionConfig,
    /// The maintenance thread's share and memory.
    pub maintenance: MaintenanceConfig,
    /// Self-repair (`spec.md` §8 Self-repair).
    pub repair: RepairConfig,
    /// The scheduled check of local files against their hashes (`spec.md` §8 Hashes).
    pub scrub: ScrubConfig,
    /// Backup (spec §8 Continuous backup).
    pub backup: BackupConfig,
    /// Clock, file system, boot identity, tzdata and entropy.
    pub env: Env,
    /// The store's query slot files under `leases/` (the query design's A1.5; default 4, 1 to 1,024): how many heavy
    /// reads run at once across the store's reader processes.
    pub query_slots: Option<u32>,
    /// Whether the store opens its manifest writer for the chunk job; set only by tests; `compaction.enabled` also opens it (Q-3575).
    pub(crate) chunk_job: bool,
}

impl StoreConfig {
    /// A configuration with every default and the system environment.
    pub fn new(dir: impl Into<PathBuf>, time_zone: impl Into<String>) -> Self {
        StoreConfig {
            dir: dir.into(),
            time_zone: time_zone.into(),
            ..StoreConfig::default()
        }
    }

    /// Sets `create_if_missing`.
    pub fn create_if_missing(mut self, create: bool) -> Self {
        self.create_if_missing = create;
        self
    }

    /// Sets the scheduled check.
    pub fn scrub(mut self, scrub: ScrubConfig) -> Self {
        self.scrub = scrub;
        self
    }

    /// Sets the environment.
    pub fn env(mut self, env: Env) -> Self {
        self.env = env;
        self
    }

    /// Sets the backend.
    pub fn backend(mut self, backend: Backend) -> Self {
        self.backend = backend;
        self
    }

    /// Sets the log configuration.
    pub fn log(mut self, log: LogConfig) -> Self {
        self.log = log;
        self
    }

    /// Sets the limits.
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Sets the tier configuration.
    pub fn tiers(mut self, tiers: TierConfig) -> Self {
        self.tiers = tiers;
        self
    }

    /// Sets the gates' resume configuration.
    pub fn conditions(mut self, conditions: ConditionsConfig) -> Self {
        self.conditions = conditions;
        self
    }

    /// Sets the summary tree configuration.
    pub fn tree(mut self, tree: TreeConfig) -> Self {
        self.tree = tree;
        self
    }

    /// Sets `compaction`.
    pub fn compaction(mut self, compaction: CompactionConfig) -> Self {
        self.compaction = compaction;
        self
    }

    /// Sets `query_slots`.
    pub fn query_slots(mut self, slots: u32) -> Self {
        self.query_slots = Some(slots);
        self
    }

    /// Sets `repair`.
    pub fn repair(mut self, repair: RepairConfig) -> Self {
        self.repair = repair;
        self
    }

    /// Sets `maintenance`.
    pub fn maintenance(mut self, maintenance: MaintenanceConfig) -> Self {
        self.maintenance = maintenance;
        self
    }

    /// Sets `backup`.
    pub fn backup(mut self, backup: BackupConfig) -> Self {
        self.backup = backup;
        self
    }

    /// Checks every key against its limits (`docs/api.md` Configuration).
    pub(crate) fn validate(&self) -> Result<(), OpenError> {
        let bad = |key, reason: &str| {
            Err(OpenError::Config {
                key,
                reason: reason.into(),
            })
        };
        let l = &self.log;
        if !(16 << 20..=1 << 30).contains(&l.segment_size) || !l.segment_size.is_multiple_of(4_096)
        {
            return bad("log.segment_size", "16 MiB to 1 GiB, a multiple of 4,096");
        }
        if l.seal_interval.is_zero() || no_time(l.seal_interval) {
            return bad("log.seal_interval", "above 0 and below 292 years");
        }
        if !(64 << 10..=8 << 20).contains(&l.max_batch_bytes) {
            return bad("log.max_batch_bytes", "64 KiB to 8 MiB");
        }
        if matches!(l.mark_sync, MarkSync::Interval(d) if d.is_zero() || no_time(d)) {
            return bad("log.mark_sync", "an interval above 0 and below 292 years");
        }
        if self.limits.ingest_queue < 1_024 {
            return bad("limits.ingest_queue", "at least 1,024");
        }
        if self.limits.ingest_queue_bytes < kvik_log::writer::MAX_CALL_BYTES {
            return bad("limits.ingest_queue_bytes", "at least 8 MiB");
        }
        if !(0.0..1.0).contains(&self.limits.disk_low.fraction) {
            return bad("limits.disk_low", "a fraction below 1");
        }
        if no_time(self.limits.future_tolerance) {
            return bad("limits.future_tolerance", "below 292 years");
        }
        let lateness = self.limits.default_lateness_bound;
        if lateness.is_zero() || no_time(lateness) {
            return bad(
                "limits.default_lateness_bound",
                "above 0 and below 292 years",
            );
        }
        if self.limits.max_consumers > MAX_CONSUMERS {
            return bad("limits.max_consumers", "at most 65,536");
        }
        if self.limits.consumer_queue == 0 {
            return bad("limits.consumer_queue", "at least 1");
        }
        if self.limits.window_memory < 4 << 10 {
            return bad("limits.window_memory", "at least 4 KiB");
        }
        if self.limits.delivery_memory < 64 << 10 {
            return bad("limits.delivery_memory", "at least 64 KiB");
        }
        if self
            .scrub
            .period
            .is_some_and(|p| p < ScrubConfig::MIN_PERIOD || no_time(p))
        {
            return bad(
                "scrub.period",
                "at least one day and below 292 years, or `None` for off",
            );
        }
        if self.compaction.run_bytes == 0 {
            return bad("compaction.run_bytes", "at least 1");
        }
        if self
            .query_slots
            .is_some_and(|n| !(1..=MAX_QUERY_SLOTS).contains(&n))
        {
            return bad("query_slots", "1 to 1,024");
        }
        if no_time(self.repair.resend_wait) {
            return bad("repair.resend_wait", "below 292 years");
        }
        let m = &self.maintenance;
        if m.cpu_share.is_some_and(|c| !(c > 0.0 && c <= 1.0)) {
            return bad("maintenance.cpu_share", "above 0 and at most 1");
        }
        if m.io_rate < 128 << 10 {
            return bad("maintenance.io_rate", "at least 128 KiB/s");
        }
        if m.memory < 8 << 20 {
            return bad("maintenance.memory", "at least 8 MiB");
        }
        let c = &self.conditions;
        if c.replay_max.span.is_zero() || no_time(c.replay_max.span) {
            return bad(
                "conditions.replay_max",
                "a span above 0 and below 292 years",
            );
        }
        if c.checkpoint_interval.is_zero() || no_time(c.checkpoint_interval) {
            return bad(
                "conditions.checkpoint_interval",
                "above 0 and below 292 years",
            );
        }
        Ok(())
    }
}

/// How far a resume replays gate transitions (`conditions.replay_max`, spec §6 Gates, Resume).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReplayMax {
    /// Most commit-clock time from the checkpoint to the resume (default 24 h).
    pub span: Duration,
    /// Most facts after the checkpoint (default 1,000,000).
    pub facts: u64,
}

impl ReplayMax {
    /// A bound of `span` and `facts`.
    pub fn new(span: Duration, facts: u64) -> Self {
        ReplayMax { span, facts }
    }
}

impl Default for ReplayMax {
    fn default() -> Self {
        ReplayMax {
            span: Duration::from_secs(24 * 3_600),
            facts: 1_000_000,
        }
    }
}

/// Gates' resume (spec §6 Gates, Resume; Q-1395). The model backend keeps the whole log and replays without bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConditionsConfig {
    /// Beyond this nothing is replayed: the gates are rebuilt from history (`transitions_not_replayed`).
    pub replay_max: ReplayMax,
    /// The longest a consumer's gate checkpoint lags its engine while the engine moves (default 60 s).
    pub checkpoint_interval: Duration,
}

impl ConditionsConfig {
    /// Sets `replay_max`.
    pub fn replay_max(mut self, replay_max: ReplayMax) -> Self {
        self.replay_max = replay_max;
        self
    }

    /// Sets `checkpoint_interval`.
    pub fn checkpoint_interval(mut self, d: Duration) -> Self {
        self.checkpoint_interval = d;
        self
    }
}

impl Default for ConditionsConfig {
    fn default() -> Self {
        ConditionsConfig {
            replay_max: ReplayMax::default(),
            checkpoint_interval: Duration::from_secs(60),
        }
    }
}

/// The summary tree over facts (design tree-memory section 11). Turning it on for a store whose tree is far behind
/// rebuilds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TreeConfig {
    /// Build and checkpoint the tree (default on, Q-2370). Off, the writer marks nothing and writes nothing under
    /// `tree/`; readers still use a tree an earlier run left while it is close enough to the cut.
    pub enabled: bool,
}

impl Default for TreeConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl TreeConfig {
    /// Sets `enabled`.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// How a loss that stayed lost is closed (`spec.md` §8 Self-repair; `api.md` keys `repair.*`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RepairAcknowledge {
    /// The engine closes it as re-send ended (default).
    #[default]
    Automatic,
    /// It waits for `acknowledge_losses` once its re-send stage has ended.
    Manual,
}

/// Self-repair (`spec.md` §8 Self-repair). A reader process reports loss states by its own copy, which should equal the
/// writer's (Q-11588).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RepairConfig {
    /// `repair.acknowledge` (default [`RepairAcknowledge::Automatic`]).
    pub acknowledge: RepairAcknowledge,
    /// `repair.resend_wait`: how long a recorded loss is offered for re-sending after its latest lost-range record
    /// (default 24 h; 0 ends the stage at once, Q-242).
    pub resend_wait: Duration,
}

impl Default for RepairConfig {
    fn default() -> Self {
        Self {
            acknowledge: RepairAcknowledge::Automatic,
            resend_wait: Duration::from_secs(24 * 60 * 60),
        }
    }
}

impl RepairConfig {
    /// Sets `acknowledge`.
    pub fn acknowledge(mut self, acknowledge: RepairAcknowledge) -> Self {
        self.acknowledge = acknowledge;
        self
    }

    /// Sets `resend_wait`.
    pub fn resend_wait(mut self, resend_wait: Duration) -> Self {
        self.resend_wait = resend_wait;
        self
    }
}

/// The chunk job: sealed segments compacted into chunk files on the maintenance thread (spec §7; chunk track design
/// 4.1). Readers serve compacted positions from chunk files; sealed segments it has compacted are removed after
/// `log.release_after` (spec §7 Release).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CompactionConfig {
    /// Compact sealed segments (default off, Q-3575).
    pub enabled: bool,
    /// A run takes listed segments until their bytes reach this (default 64 MiB).
    pub run_bytes: u64,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            run_bytes: 64 << 20,
        }
    }
}

impl CompactionConfig {
    /// Sets `enabled`.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Sets `run_bytes`.
    pub fn run_bytes(mut self, run_bytes: u64) -> Self {
        self.run_bytes = run_bytes;
        self
    }
}

/// The scheduled check of local files against their hashes (`spec.md` §8 Hashes, Q-10251).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScrubConfig {
    /// The time over which every live local file is read once (default 30 days, at least one day and at most
    /// `i64::MAX` ns; `None` turns the check off).
    pub period: Option<Duration>,
}

impl ScrubConfig {
    /// The shortest `period`.
    pub const MIN_PERIOD: Duration = Duration::from_secs(86_400);
}

impl Default for ScrubConfig {
    fn default() -> Self {
        Self {
            period: Some(Duration::from_secs(30 * 86_400)),
        }
    }
}

/// Backup (spec §8 Continuous backup; backup-81d 3.1 Health, Q-10245).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct BackupConfig {
    /// Uploads failing for this long report `Reason::BackupStalled` (default 1 hour).
    pub stall_after: Duration,
}

impl BackupConfig {
    /// Sets `stall_after`.
    pub fn stall_after(mut self, stall_after: Duration) -> Self {
        self.stall_after = stall_after;
        self
    }
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            stall_after: Duration::from_secs(3_600),
        }
    }
}

/// The maintenance thread's share of the machine, which the chunk job keeps within (compaction design §4).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct MaintenanceConfig {
    /// The fraction of one core the job may work, above 0 and at most 1 (default 0.25, 0.15 on one core).
    pub cpu_share: Option<f64>,
    /// Bytes a second the job may read and write (default 8 MiB/s).
    pub io_rate: u64,
    /// Bytes the job may hold (default 32 MiB).
    pub memory: u64,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            cpu_share: None,
            io_rate: 8 << 20,
            memory: 32 << 20,
        }
    }
}

impl MaintenanceConfig {
    /// Sets `cpu_share`.
    pub fn cpu_share(mut self, cpu_share: f64) -> Self {
        self.cpu_share = Some(cpu_share);
        self
    }

    /// Sets `io_rate`.
    pub fn io_rate(mut self, io_rate: u64) -> Self {
        self.io_rate = io_rate;
        self
    }

    /// Sets `memory`.
    pub fn memory(mut self, memory: u64) -> Self {
        self.memory = memory;
        self
    }
}

/// How often the mark file is synced (spec §3 Durable mark).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MarkSync {
    /// On a timer (`mark_sync_interval`), and at once for a batch holding an entry that is not a fact or the first
    /// batch in a segment (Q-630).
    Interval(Duration),
    /// At every commit.
    EveryCommit,
}

/// Log configuration (spec §3). The model backend uses
/// [`LogConfig::seal_interval`] only; the durable backend uses every key.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LogConfig {
    /// Segment size (default 64 MiB; 16 MiB to 1 GiB, a multiple of 4,096). Above the default, attaching a bucket
    /// warns (Q-970).
    pub segment_size: u64,
    /// A segment is sealed after this long at the latest (default 5 minutes; above 0, at most `i64::MAX` ns).
    pub seal_interval: Duration,
    /// The ceiling of the batch-sync interval (default 10 ms; 0 disables the sync-rate budget; spec §3 Group
    /// commit, Q-981).
    pub min_sync_interval: Duration,
    /// The least batch-sync interval: batch syncs run at most one per floor over time, plus a burst of four
    /// (default 2 ms; at or above `min_sync_interval` the interval is fixed; spec §3 Group commit, Q-710, Q-981).
    pub sync_interval_floor: Duration,
    /// Largest batch (default 1 MiB; 64 KiB to 8 MiB).
    pub max_batch_bytes: u64,
    /// Mark sync (default every second; an interval above 0 and at most `i64::MAX` ns).
    pub mark_sync: MarkSync,
    /// Commit a call on its caller's thread when no other commit runs, rather than on the writer thread (default
    /// off; spec §3 Threads, Q-3207).
    pub commit_on_caller: bool,
    /// `log.release_after`: a sealed segment whose positions are all in live compacted files is removed this long
    /// after the later of its last commit and its holders' publish (default 7 days, run only with `compaction.enabled`;
    /// `None` never releases; spec §7 Release, Q-7061, Q-4253).
    pub release_after: Option<Duration>,
}

impl Default for LogConfig {
    fn default() -> Self {
        LogConfig {
            segment_size: DEFAULT_SEGMENT_SIZE,
            seal_interval: Duration::from_secs(300),
            min_sync_interval: Duration::from_millis(10),
            sync_interval_floor: kvik_log::writer::DEFAULT_SYNC_INTERVAL_FLOOR,
            max_batch_bytes: 1 << 20,
            mark_sync: MarkSync::Interval(Duration::from_secs(1)),
            commit_on_caller: kvik_log::writer::COMMIT_ON_CALLER_DEFAULT,
            release_after: Some(Duration::from_secs(7 * 24 * 3_600)),
        }
    }
}

/// The default `log.segment_size`, the size at which a start's cost on a crafted or damaged file is measured (Q-970).
const DEFAULT_SEGMENT_SIZE: u64 = 64 << 20;

impl LogConfig {
    /// The warning for a store that reads files from a bucket, which others may be able to write: `None` at or below
    /// the default segment size, the only size the cost of a crafted or damaged file is promised at (Q-970).
    pub(crate) fn bucket_warning(&self) -> Option<String> {
        (self.segment_size > DEFAULT_SEGMENT_SIZE).then(|| {
            format!(
                "log.segment_size is {} bytes, {:.1} times the default of 64 MiB: if others can write the bucket this \
                 store reads files from, a crafted or damaged file can cost a start about that many times the figure \
                 measured per file at the default (Q-970)",
                self.segment_size,
                self.segment_size as f64 / DEFAULT_SEGMENT_SIZE as f64
            )
        })
    }
}

/// The low disk mark: free space below either value.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct DiskLow {
    /// Fraction of the file system (default 0.05), in whole per cent; the larger of this and `bytes` applies.
    pub fraction: f64,
    /// Bytes (default 2 GiB).
    pub bytes: u64,
}

impl DiskLow {
    /// The fraction in whole per cent, as the writer and compaction apply it (Q-8200).
    pub(crate) fn percent(&self) -> u8 {
        (self.fraction * 100.0).round() as u8
    }
}

impl Default for DiskLow {
    fn default() -> Self {
        DiskLow {
            fraction: 0.05,
            bytes: 2 << 30,
        }
    }
}

/// Queue sizes, ceilings and disk marks (spec §3, §4, §9 row 30).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Limits {
    /// Readings the ingest queue holds (default 65,536; at least 1,024). A
    /// call is at most `min(65,536, ingest_queue)` readings.
    pub ingest_queue: usize,
    /// Data-block bytes the ingest queue holds; at least 8 MiB (Q-115 (n)).
    pub ingest_queue_bytes: u64,
    /// Ceiling on the number of series (default 100,000).
    pub series_ceiling: u32,
    /// Low mark: health degrades; compaction pauses while release is off (spec §3 Disk space).
    pub disk_low: DiskLow,
    /// Critical mark: ingest waits (default 512 MiB).
    pub disk_critical: u64,
    /// A reading further ahead than this is `future` (default 60 s; at most `i64::MAX` ns).
    pub future_tolerance: Duration,
    /// Lateness bound of a series that declares none (default 5 minutes; above 0, at most `i64::MAX` ns, Q-13448).
    pub default_lateness_bound: Duration,
    /// Deliveries a consumer's queue holds before it switches to catch-up
    /// (default 4,096; a key of roadmap 5.2).
    pub consumer_queue: usize,
    /// Consumers a store can have; the model backend reserves this many
    /// consumer slots when the store is created (default 64, at most 65,536, Q-13445).
    pub max_consumers: usize,
    /// Bytes the recent windows may hold in all (spec §5.1, Q-751): half for the writer's decision windows and
    /// revised-key index, half for the deliverer's windows; beyond it the oldest entries are read from the log
    /// instead. Default [`WINDOW_MEMORY_DESKTOP`]; [`WINDOW_MEMORY_MINIMAL`] suits the minimal hardware class.
    pub window_memory: u64,
    /// Bytes the deliverer may hold of the kept log for consumers behind live, counted at 224 bytes a record (Q-12516);
    /// beyond it the oldest records are read from the log again when a consumer needs them. Default
    /// 64 MiB; at least 64 KiB.
    pub delivery_memory: u64,
}

/// The default `limits.delivery_memory`.
pub const DELIVERY_MEMORY_DEFAULT: u64 = 64 << 20;

/// The default `limits.window_memory`, for the desktop class (4 or more cores, 8 GB or more).
pub const WINDOW_MEMORY_DESKTOP: u64 = 512 << 20;
/// `limits.window_memory` for the minimal class (1 to 3 GB of memory).
pub const WINDOW_MEMORY_MINIMAL: u64 = 64 << 20;

impl Default for Limits {
    fn default() -> Self {
        Limits {
            ingest_queue: 65_536,
            ingest_queue_bytes: 64 << 20,
            series_ceiling: 100_000,
            disk_low: DiskLow::default(),
            disk_critical: 512 << 20,
            future_tolerance: Duration::from_secs(60),
            default_lateness_bound: Duration::from_secs(300),
            consumer_queue: 4_096,
            max_consumers: 64,
            window_memory: WINDOW_MEMORY_DESKTOP,
            delivery_memory: DELIVERY_MEMORY_DEFAULT,
        }
    }
}

/// Tier configuration (spec §8). Not used by the model backend.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct TierConfig {
    /// The cold tier's path, if any.
    pub cold: Option<PathBuf>,
    /// Age after which revision chunks and sealed log segments leave the hot
    /// tier once verified elsewhere (default 90 days).
    pub eviction_age: Duration,
    /// Fill ratio above which verified files leave the hot tier (default
    /// 0.7).
    pub fill_threshold: f64,
}

impl Default for TierConfig {
    fn default() -> Self {
        TierConfig {
            cold: None,
            eviction_age: Duration::from_secs(90 * 24 * 3_600),
            fill_threshold: 0.7,
        }
    }
}

/// Configuration of [`Reader::open`](crate::Reader::open).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ReaderConfig {
    /// The store directory.
    pub dir: PathBuf,
    /// The backend (default [`Backend::Durable`]); it must be the one the
    /// store's writer uses.
    pub backend: Backend,
    /// The environment.
    pub env: Env,
    /// How often the lease is renewed at the latest (default and most 30 minutes, Q-13446).
    pub lease_refresh: Duration,
    /// The longest a read holds its cut, counted from the last check that found its epoch current (spec §7
    /// Readers; default 30 minutes, at most an hour, zero refused): a read held longer ends with
    /// [`QueryError::CutExpired`](crate::QueryError::CutExpired).
    pub cut_max_age: Duration,
    /// The cap on what the reader's queries allocate together (the query design's §1 Memory; default 64 MiB, at least
    /// 32 MiB): a read that needs more works in more passes, with equal results (Q-1063).
    pub memory: u64,
    /// Heavy reads at once in this process when the store has no slot files it can use (the query design's A1.5;
    /// default 4, 1 to 1,024).
    pub query_slots: u32,
    /// How long a heavy read waits for a slot before [`QueryError::Busy`](crate::QueryError::Busy) (default 2 s).
    pub admission_wait: Duration,
    /// Each heavy read's budget on bytes read a second after its first 16 MiB (the query design's §3.4; default
    /// `None`, off; zero is refused, Q-13447); halved while the writer's pressure flag is in force.
    pub query_bytes_per_sec: Option<u64>,
    /// Each heavy read's budget on rows decoded a second (default `None`, off; zero is refused); halved under
    /// pressure.
    pub query_rows_per_sec: Option<u64>,
    /// Light calls a second across this reader (default `None`, off; zero is refused); a call past the rate waits.
    pub light_units_per_sec: Option<u64>,
    /// Self-repair, for the loss states this reader reports; the writer's (Q-11588).
    pub repair: RepairConfig,
    /// The facts one heavy read may scan, as estimated before its first pass and counted as it reads (the query
    /// design's P6; default `None`, no limit): past it the read ends with
    /// [`QueryError::TooLarge`](crate::QueryError::TooLarge). Zero is refused.
    pub max_scan: Option<u64>,
    /// Reads the sealed segments past the series directories however many there are (default `false`): without it
    /// a read finding more than its allowance (64 MiB, or the longest sealed segment) of them ends with
    /// [`QueryError::DirectoryUnavailable`](crate::QueryError::DirectoryUnavailable) (`format.md` A.18).
    pub scan_uncovered: bool,
}

impl ReaderConfig {
    /// A reader configuration with the system environment.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        ReaderConfig {
            dir: dir.into(),
            backend: Backend::Durable,
            env: Env::system(),
            lease_refresh: Duration::from_secs(30 * 60),
            cut_max_age: Duration::from_secs(30 * 60),
            memory: 64 << 20,
            query_slots: DEFAULT_QUERY_SLOTS,
            admission_wait: Duration::from_secs(2),
            query_bytes_per_sec: None,
            query_rows_per_sec: None,
            light_units_per_sec: None,
            repair: RepairConfig::default(),
            max_scan: None,
            scan_uncovered: false,
        }
    }

    /// Sets the environment.
    pub fn env(mut self, env: Env) -> Self {
        self.env = env;
        self
    }

    /// Sets the backend.
    pub fn backend(mut self, backend: Backend) -> Self {
        self.backend = backend;
        self
    }

    /// Sets the lease refresh interval.
    pub fn lease_refresh(mut self, d: Duration) -> Self {
        self.lease_refresh = d;
        self
    }

    /// Sets the longest a read holds its cut.
    pub fn cut_max_age(mut self, d: Duration) -> Self {
        self.cut_max_age = d;
        self
    }

    /// Sets the memory cap of the reader's queries.
    pub fn memory(mut self, bytes: u64) -> Self {
        self.memory = bytes;
        self
    }

    /// Sets the process-local slot count.
    pub fn query_slots(mut self, slots: u32) -> Self {
        self.query_slots = slots;
        self
    }

    /// Sets how long a heavy read waits for a slot.
    pub fn admission_wait(mut self, d: Duration) -> Self {
        self.admission_wait = d;
        self
    }

    /// Sets each heavy read's budgets on bytes read and rows decoded a second.
    pub fn query_budgets(mut self, bytes_per_sec: u64, rows_per_sec: u64) -> Self {
        self.query_bytes_per_sec = Some(bytes_per_sec);
        self.query_rows_per_sec = Some(rows_per_sec);
        self
    }

    /// Sets the light calls a second.
    pub fn light_units(mut self, per_sec: u64) -> Self {
        self.light_units_per_sec = Some(per_sec);
        self
    }

    /// Sets `repair`.
    pub fn repair(mut self, repair: RepairConfig) -> Self {
        self.repair = repair;
        self
    }

    /// Sets the facts one heavy read may scan.
    pub fn max_scan(mut self, facts: Option<u64>) -> Self {
        self.max_scan = facts;
        self
    }

    /// Sets whether reads scan sealed segments past the series directories beyond the allowance.
    pub fn scan_uncovered(mut self, scan: bool) -> Self {
        self.scan_uncovered = scan;
        self
    }

    /// Checks every key against its limits (`docs/api.md` Reader processes).
    pub(crate) fn validate(&self) -> Result<(), OpenError> {
        let bad = |key, reason: &str| {
            Err(OpenError::Config {
                key,
                reason: reason.into(),
            })
        };
        // The log reader would shorten either (Q-13446): readers and the writer's retirement count on both bounds.
        if self.lease_refresh > kvik_log::lease::LEASE_REFRESH {
            return bad("lease_refresh", "at most 30 minutes");
        }
        if self.cut_max_age.is_zero() || self.cut_max_age > kvik_log::lease::LEASE_EXPIRY {
            return bad("cut_max_age", "above 0 and at most an hour");
        }
        if !(1..=MAX_QUERY_SLOTS).contains(&self.query_slots) {
            return bad("query_slots", "1 to 1,024");
        }
        if self.max_scan == Some(0) {
            return bad("max_scan", "must be above zero");
        }
        if self.memory < crate::durable::LEAST_MEMORY {
            return bad("memory", "must be at least 32 MiB");
        }
        for (key, rate) in [
            ("query_bytes_per_sec", self.query_bytes_per_sec),
            ("query_rows_per_sec", self.query_rows_per_sec),
            ("light_units_per_sec", self.light_units_per_sec),
        ] {
            if rate == Some(0) {
                return bad(key, "at least 1, or `None` for off");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Q-3207.
    #[test]
    fn commits_are_on_the_calling_thread_by_default_only_with_the_test_feature() {
        let on = cfg!(feature = "unstable-commit-on-caller-default");
        assert_eq!(LogConfig::default().commit_on_caller, on);
    }

    #[test]
    fn the_bucket_warning_is_given_above_the_default_segment_size_only_and_names_the_ratio() {
        let mut log = LogConfig::default();
        assert_eq!(log.bucket_warning(), None);
        log.segment_size = 16 << 20;
        assert_eq!(log.bucket_warning(), None);
        log.segment_size = (64 << 20) + 4_096;
        assert!(log.bucket_warning().is_some());
        log.segment_size = 1 << 30;
        let w = log.bucket_warning().unwrap();
        assert!(w.contains("1073741824 bytes, 16.0 times"), "{w}");
    }

    #[test]
    fn a_new_reader_config_has_no_scan_limit_and_no_scan_and_the_setters_set_them() {
        let c = ReaderConfig::new("d");
        assert_eq!((c.max_scan, c.scan_uncovered), (None, false));
        let c = c.max_scan(Some(7)).scan_uncovered(true);
        assert_eq!((c.max_scan, c.scan_uncovered), (Some(7), true));
    }

    #[test]
    fn a_delivery_memory_below_64_kib_is_refused_and_64_kib_is_accepted() {
        let mut c = StoreConfig::new("d", "Etc/UTC");
        c.limits.delivery_memory = (64 << 10) - 1;
        assert!(c.validate().is_err());
        c.limits.delivery_memory = 64 << 10;
        assert!(c.validate().is_ok());
    }

    #[test]
    fn a_time_of_a_config_is_taken_to_292_years_and_refused_a_nanosecond_past_it() {
        type Set = fn(&mut StoreConfig, Duration);
        let keys: [(&str, Set); 5] = [
            ("log.seal_interval", |c, d| c.log.seal_interval = d),
            ("log.mark_sync", |c, d| {
                c.log.mark_sync = MarkSync::Interval(d)
            }),
            ("limits.future_tolerance", |c, d| {
                c.limits.future_tolerance = d
            }),
            ("limits.default_lateness_bound", |c, d| {
                c.limits.default_lateness_bound = d
            }),
            ("scrub.period", |c, d| c.scrub.period = Some(d)),
        ];
        for (key, set) in keys {
            let mut c = StoreConfig::new("d", "Etc/UTC");
            set(&mut c, Duration::from_nanos(i64::MAX as u64));
            assert!(c.validate().is_ok(), "{key}");
            set(&mut c, Duration::from_nanos(i64::MAX as u64 + 1));
            let got = c.validate();
            assert!(matches!(got, Err(OpenError::Config { key: k, .. }) if k == key));
        }
    }

    #[test]
    fn a_store_config_takes_65_536_consumers_and_no_more() {
        let mut c = StoreConfig::new("d", "Etc/UTC");
        c.limits.max_consumers = 65_536;
        assert!(c.validate().is_ok());
        c.limits.max_consumers += 1;
        assert!(c.validate().is_err());
    }

    /// Q-13446: the log reader would hold these at the bound without a word.
    #[test]
    fn a_reader_config_takes_the_lease_times_the_log_reader_keeps_and_no_longer() {
        let c = || ReaderConfig::new("d");
        let ns = Duration::from_nanos(1);
        assert!(
            c().lease_refresh(kvik_log::lease::LEASE_REFRESH)
                .validate()
                .is_ok()
        );
        assert!(
            c().lease_refresh(kvik_log::lease::LEASE_REFRESH + ns)
                .validate()
                .is_err()
        );
        assert!(
            c().cut_max_age(kvik_log::lease::LEASE_EXPIRY)
                .validate()
                .is_ok()
        );
        assert!(
            c().cut_max_age(kvik_log::lease::LEASE_EXPIRY + ns)
                .validate()
                .is_err()
        );
    }

    #[test]
    fn a_new_store_config_has_the_tree_on() {
        assert!(TreeConfig::default().enabled);
        assert!(StoreConfig::new("d", "Etc/UTC").tree.enabled);
    }
}
