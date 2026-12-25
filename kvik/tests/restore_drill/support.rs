//! The rig of the restore drill tests: stores on real files under one temporary directory, an in-memory bucket behind
//! the S3 sink, and what a store must read the same after a restore.

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::future::Future;
use std::ops::Range;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use kvik::env::{Env, FixedEntropy, ManualClock, StdFs};
use kvik::{
    Ack, Aggregate, Backend, BackupConfig, BackupError, BackupSink, BackupStats, ChangedAtKind,
    CompactionConfig, Encryption, Fact, FillLevel, Health, ListPage, LogConfig, LossReport,
    MaintenanceConfig, Outcome, Position, QueryError, Reader, Reading, Reason, RestoreMode,
    ScrubConfig, SeriesId, SeriesInfo, SeriesSpec, SinkError, SinkFuture, Store, StoreConfig,
    Stored, View, Window, WindowResult,
};
use kvik_log::batch::SegmentIdentity;
use kvik_log::name::SegmentName;
use kvik_log::store::{LOG_DIR, read_descriptor};
use kvik_sink::S3Sink;
use kvik_sink::fake::FakeBucket;

use crate::common::durable::gauge;
use crate::common::{at, start};

pub const KEY: [u8; 32] = [7; 32];

/// The longest a wait lasts that is not the maintenance thread's to end.
pub const PATIENCE: Duration = Duration::from_secs(120);

/// The longest wait for a release or a compaction, which are tried again only every 60 s of real time and may take
/// several tries.
pub const RETRY_PATIENCE: Duration = Duration::from_secs(420);

/// Whether the platform can drop a file's cached pages, without which nothing is released (spec §7 Release, Q-4531).
pub const RELEASES: bool = cfg!(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd"
));

pub const RELEASE_AFTER: Duration = Duration::from_secs(60);

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// `common::block_on` with a deadline long enough for a restore.
pub fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut Context::from_waker(&waker)) {
            return v;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "the future did not complete");
        thread::park_timeout(left);
    }
}

/// Waits until `f` gives a value, `on_failure` naming what stood in the way.
pub fn wait<T>(what: &str, on_failure: impl Fn() -> String, f: impl FnMut() -> Option<T>) -> T {
    wait_for(PATIENCE, what, on_failure, f)
}

pub fn wait_for<T>(
    patience: Duration,
    what: &str,
    on_failure: impl Fn() -> String,
    mut f: impl FnMut() -> Option<T>,
) -> T {
    let deadline = Instant::now() + patience;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(
            Instant::now() < deadline,
            "never came: {what}\n{}",
            on_failure()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn state(s: &Store) -> String {
    let st = s.stats();
    format!("{:#?}\n{:#?}\n{:?}", st.backup, st.maintenance, s.health())
}

/// A temporary directory of store directories, removed at the end, and one manual clock for them all.
pub struct Rig {
    root: PathBuf,
    pub clock: ManualClock,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Rig {
    pub fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("kvik-drill-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        Rig {
            root,
            clock: ManualClock::new(start()),
        }
    }

    pub fn dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// Real files, the rig's clock, and entropy no other environment of the process repeats.
    pub fn env(&self) -> Env {
        static SEED: AtomicU64 = AtomicU64::new(1);
        let mut env = Env::test(self.clock.clone());
        env.fs = Arc::new(StdFs);
        env.entropy = Arc::new(FixedEntropy::new(
            SEED.fetch_add(1, Ordering::Relaxed) << 32,
        ));
        env
    }

    /// Seals run on real time, whatever the manual clock says (Q-12786).
    pub fn config(&self, name: &str, seal_interval: Duration) -> StoreConfig {
        let mut log = LogConfig::default();
        log.segment_size = 16 << 20;
        log.seal_interval = seal_interval;
        log.release_after = Some(RELEASE_AFTER);
        let mut scrub = ScrubConfig::default();
        scrub.period = None;
        StoreConfig::new(self.dir(name), "Europe/London")
            .create_if_missing(true)
            .env(self.env())
            .log(log)
            .scrub(scrub)
            .backup(BackupConfig::default())
            .maintenance(MaintenanceConfig::default().cpu_share(1.0))
            .compaction(CompactionConfig::default().enabled(true).run_bytes(4_096))
    }

    pub fn open(&self, name: &str) -> Store {
        block_on(Store::open(self.config(name, Duration::from_millis(100)))).unwrap()
    }

    /// The reference model on the same clock, the read oracle.
    pub fn model(&self) -> Store {
        let config = StoreConfig::new(self.dir("model"), "Europe/London")
            .create_if_missing(true)
            .backend(Backend::Model)
            .env(Env::test(self.clock.clone()));
        block_on(Store::open(config)).unwrap()
    }

    pub fn restore(
        &self,
        name: &str,
        sink: &Arc<S3Sink>,
        key: [u8; 32],
        mode: RestoreMode,
    ) -> Result<Position, BackupError> {
        let (dir, key, env) = (self.dir(name), Encryption::Key(key), self.env());
        let report = match mode {
            RestoreMode::Drill => {
                block_on(Store::restore_in(dir, NoPuts(sink.clone()), key, mode, env))
            }
            _ => block_on(Store::restore_in(dir, sink.clone(), key, mode, env)),
        };
        report.map(|r| r.restored_end)
    }

    /// Restores, calling again while the listing misses a record its marker names, and returns the end and the calls
    /// refused. The lag is the bucket's, or a running store's upload between two requests (Q-12790).
    pub fn restored(&self, name: &str, sink: &Arc<S3Sink>, mode: RestoreMode) -> (Position, u32) {
        for refused in 0..20 {
            match self.restore(name, sink, KEY, mode.clone()) {
                Ok(end) => return (end, refused),
                Err(BackupError::Sink(SinkError::Transient { .. })) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
        panic!("the listing caught up long ago");
    }

    /// The sealed segments in a store's log directory.
    pub fn sealed(&self, name: &str) -> BTreeSet<(u32, u64)> {
        std::fs::read_dir(self.dir(name).join(LOG_DIR))
            .unwrap()
            .filter_map(|e| SegmentName::parse(e.unwrap().file_name().to_str()?))
            .filter(|n| n.sealed)
            .map(|n| (n.generation, n.file_id))
            .collect()
    }

    pub fn store_id(&self, name: &str) -> [u8; 16] {
        read_descriptor(&StdFs, &self.dir(name)).unwrap().store_id
    }

    /// The last position the sealed segments of a store hold. A segment released meanwhile is passed over.
    pub fn sealed_through(&self, name: &str) -> Option<Position> {
        let store_id = self.store_id(name);
        self.sealed(name)
            .into_iter()
            .filter_map(|(generation, file_id)| {
                let id = SegmentIdentity {
                    store_id,
                    file_id,
                    generation,
                };
                let f =
                    kvik_log::writer::describe_sealed(&StdFs, &self.dir(name).join(LOG_DIR), &id);
                let (_, sequence) = f.ok()?.sequences?;
                Some(Position {
                    generation,
                    sequence,
                })
            })
            .max()
    }

    pub fn wait_sealed(&self, name: &str, s: &Store, p: Position) {
        wait(
            &format!("a timed seal through {p}"),
            || format!("sealed {:?}\n{}", self.sealed(name), state(s)),
            || (self.sealed_through(name)? >= p).then_some(()),
        );
    }
}

impl Rig {
    /// Moves the clock past the release hold and the grace hour, and returns those of `before` the store has removed:
    /// none where the platform releases nothing.
    pub fn wait_released(
        &self,
        name: &str,
        s: &Store,
        before: &BTreeSet<(u32, u64)>,
    ) -> BTreeSet<(u32, u64)> {
        self.clock
            .advance(RELEASE_AFTER + Duration::from_secs(3_600 + 60));
        if !RELEASES {
            return BTreeSet::new();
        }
        let gone = wait_for(
            RETRY_PATIENCE,
            "a released segment",
            || state(s),
            || {
                // The hour after which an idle lease expires starts at the release's first look at it (Q-9971), so the
                // clock goes on: more than an hour between two tries of the release.
                self.clock.advance(Duration::from_secs(2));
                let gone: BTreeSet<_> = before.difference(&self.sealed(name)).copied().collect();
                (!gone.is_empty()).then_some(gone)
            },
        );
        wait(
            "the release in the statistics",
            || state(s),
            || (s.stats().maintenance.released_segments > 0).then_some(()),
        );
        gone
    }
}

pub fn attach(s: &Store, sink: &Arc<S3Sink>) -> Result<(), BackupError> {
    block_on(s.attach_backup(sink.clone(), Encryption::Key(KEY)))
}

/// Whether nothing through `p` is left to upload. One record stays queued at rest (Q-10521).
pub fn uploaded(st: &BackupStats, p: Position) -> bool {
    st.queued_files == 0 && st.queued_records <= 1 && st.backed_up_through >= Some(p)
}

/// Waits until everything through `p` is backed up and neither the uploads nor the chunk job have moved for two
/// seconds.
pub fn at_rest(s: &Store, p: Position) {
    let mut since = Instant::now();
    let mut last = None;
    wait(
        &format!("rest, backed up through {p}"),
        || state(s),
        || {
            // Q-12792: keeps the loss watch out of a segment released meanwhile.
            let _ = s.health();
            let st = s.stats();
            let now = (
                st.backup.uploaded_files,
                st.backup.backed_up_through,
                st.backup.queued_records,
                st.maintenance.runs,
                st.maintenance.released_segments,
            );
            if last.as_ref() != Some(&now) {
                last = Some(now);
                since = Instant::now();
            }
            if !uploaded(&st.backup, p) {
                since = Instant::now();
            }
            (since.elapsed() >= Duration::from_secs(2)).then_some(())
        },
    );
}

/// A sink that panics at a write, so that one whose error is ignored fails too: a running store's own uploads hide a
/// drill's in the bucket.
struct NoPuts(Arc<S3Sink>);

impl BackupSink for NoPuts {
    fn put<'a>(&'a self, key: &'a str, _: Arc<[u8]>, _: [u8; 32]) -> SinkFuture<'a, Stored> {
        panic!("a drill tried to write {key}")
    }
    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>> {
        self.0.stat(key)
    }
    fn get<'a>(&'a self, key: &'a str, range: Option<Range<u64>>) -> SinkFuture<'a, Vec<u8>> {
        self.0.get(key, range)
    }
    fn list<'a>(&'a self, prefix: &'a str, after: Option<&'a str>) -> SinkFuture<'a, ListPage> {
        self.0.list(prefix, after)
    }
}

/// Whether the bucket still holds every object of `before` as it was. New ones may be the running source's own; one
/// from a drill panics ([`NoPuts`]).
pub fn unchanged(b: &FakeBucket, before: &[(String, Option<Vec<u8>>)]) -> bool {
    before.iter().all(|(k, bytes)| b.object(k) == *bytes)
}

/// Every key and its bytes.
pub fn contents(b: &FakeBucket) -> Vec<(String, Option<Vec<u8>>)> {
    b.keys()
        .into_iter()
        .map(|k| {
            let bytes = b.object(&k);
            (k, bytes)
        })
        .collect()
}

/// The files of `kind` in the bucket, as (generation, file id).
pub fn copies(b: &FakeBucket, store_id: [u8; 16], of: u8) -> BTreeSet<(u32, u64)> {
    let keys = kvik_backup::keys::Keys::new(store_id);
    b.keys()
        .iter()
        .filter_map(|k| match keys.parse(k)? {
            kvik_backup::keys::ObjectName::File {
                file, generation, ..
            } if file.kind == of => Some((generation, file.file_id)),
            _ => None,
        })
        .collect()
}

/// Every fact of a series in a view.
pub fn read(r: &Reader, id: SeriesId, view: View) -> Result<Vec<Fact>, QueryError> {
    r.facts(id, at(-1_000_000)..at(1_000_000), view)?.collect()
}

/// What a store reads up to a position.
#[derive(Clone, Debug, PartialEq)]
pub struct Reads {
    registry: Vec<SeriesInfo>,
    facts: Vec<(SeriesId, &'static str, Vec<Fact>)>,
    windows: Vec<(SeriesId, WindowResult)>,
    losses: Vec<LossReport>,
}

impl Reads {
    /// Reads `ids` in each view, as of `cut` and as of the time the latest fact at or below it came in among them.
    /// Nothing of `ids` may lie above `up_to`.
    pub fn of(r: &Reader, ids: &[SeriesId], up_to: Position, cut: Position) -> Self {
        let mut facts = Vec::new();
        let came_in = |id: &SeriesId| read(r, *id, View::AsOf(cut)).unwrap();
        let time = ids.iter().flat_map(came_in).map(|f| f.received_at).max();
        for &id in ids {
            for (label, view) in [
                ("current", View::Current),
                ("history", View::History),
                ("as of", View::AsOf(cut)),
                ("as of time", View::AsOfTime(time.unwrap())),
            ] {
                let got = read(r, id, view).unwrap();
                assert!(got.iter().all(|f| f.position <= up_to), "{id:?} {label}");
                assert!(
                    !got.is_empty() || label.starts_with("as of"),
                    "{id:?} {label}"
                );
                facts.push((id, label, got));
            }
        }
        Reads {
            registry: ids.iter().map(|&id| r.series(id).unwrap()).collect(),
            facts,
            windows: ids
                .iter()
                .map(|&id| {
                    let w = Window::absolute(at(0)..at(3_600));
                    (id, r.window(id, w, Aggregate::Avg).unwrap())
                })
                .collect(),
            losses: r.losses(),
        }
    }

    /// The same without positions, which the model counts in its own way.
    pub fn without_positions(mut self) -> Self {
        for f in self.facts.iter_mut().flat_map(|(_, _, f)| f) {
            f.position = Position {
                generation: 0,
                sequence: 0,
            };
        }
        self
    }
}

/// Panics at the first difference, rather than printing both reads whole.
pub fn assert_same(a: &Reads, b: &Reads, what: &str) {
    fn each<T: PartialEq + Debug>(a: &[T], b: &[T], what: &str) {
        for (x, y) in a.iter().zip(b) {
            assert_eq!(x, y, "{what}");
        }
        assert_eq!(a.len(), b.len(), "{what}");
    }
    each(&a.registry, &b.registry, &format!("{what}: registry"));
    for ((ia, la, fa), (ib, lb, fb)) in a.facts.iter().zip(&b.facts) {
        assert_eq!((ia, la), (ib, lb));
        each(fa, fb, &format!("{what}: {la} facts of {ia:?}"));
    }
    each(&a.windows, &b.windows, &format!("{what}: windows"));
    each(&a.losses, &b.losses, &format!("{what}: losses"));
    assert_eq!(a, b, "{what}");
}

/// A store and the model fed the same calls at the same instants.
pub struct Fed<'a> {
    pub rig: &'a Rig,
    pub model: &'a Store,
    pub ids: Vec<SeriesId>,
    /// The last acknowledged position of the store and of the model.
    pub last: Option<(Position, Position)>,
}

impl Fed<'_> {
    pub fn define(&mut self, s: &Store, spec: SeriesSpec) -> SeriesId {
        // Named, because the model reports a default bound as none and the durable store as its value.
        let spec = spec.lateness_bound(Duration::from_secs(300));
        let id = block_on(s.define_series(spec.clone())).unwrap();
        assert_eq!(block_on(self.model.define_series(spec)).unwrap(), id);
        self.ids.push(id);
        id
    }

    /// Emits to both and advances the clock a second.
    pub fn emit(&mut self, s: &Store, readings: &[Reading]) -> Ack {
        let ack = block_on(s.emit(readings)).unwrap();
        let expected = block_on(self.model.emit(readings)).unwrap();
        let shape = |a: &Ack| -> Vec<Outcome> {
            a.outcomes
                .iter()
                .map(|o| match *o {
                    Outcome::Recorded {
                        outranked,
                        unchecked,
                        rounded,
                        out_of_range,
                        ..
                    } => Outcome::Recorded {
                        position: Position {
                            generation: 0,
                            sequence: 0,
                        },
                        outranked,
                        unchecked,
                        rounded,
                        out_of_range,
                    },
                    o => o,
                })
                .collect()
        };
        assert_eq!(shape(&ack), shape(&expected));
        if let (Some(p), Some(m)) = (ack.last(), expected.last()) {
            self.last = Some((p, m));
        }
        self.rig.clock.advance(Duration::from_secs(1));
        ack
    }

    /// The last position acknowledged by the store.
    pub fn acked(&self) -> Position {
        self.last.unwrap().0
    }
}

pub fn price(name: &str) -> SeriesSpec {
    gauge(name).versioned(ChangedAtKind::Version)
}

/// Whether health holds nothing against the store. The tree job's cut can expire under a clock that passes hours in a
/// second, which slows reads and says nothing of the backup; and the host's disk may be past the fill level of a notice
/// or a warning, neither of which changes behaviour.
pub fn healthy(s: &Store) -> bool {
    match s.health() {
        Health::Ok => true,
        Health::Degraded { reasons } => reasons.iter().all(|r| {
            matches!(
                r,
                Reason::TreeBehind { .. }
                    | Reason::DiskFilling {
                        level: FillLevel::Notice | FillLevel::Warning,
                        ..
                    }
            )
        }),
        _ => false,
    }
}

/// Waits for health to hold nothing against the store. After the clock's jump past a release, a segment the chunk job has
/// yet to take reads as hours behind (`CompactionBehind`) until the job plans again.
pub fn wait_healthy(s: &Store) {
    wait_for(
        RETRY_PATIENCE,
        "health",
        || state(s),
        || healthy(s).then_some(()),
    );
}
