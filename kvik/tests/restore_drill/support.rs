//! The rig of the restore drill tests: stores on real files under one temporary directory, an in-memory bucket behind
//! the S3 sink, and what a store must read the same after a restore.

#![allow(dead_code)]

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::future::Future;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use kvik::env::{Env, FixedEntropy, ManualClock, StdFs};
use kvik::{
    Ack, Aggregate, Backend, BackupConfig, BackupError, ChangedAtKind, CompactionConfig,
    Encryption, Fact, Health, LogConfig, LossReport, MaintenanceConfig, Outcome, Position, Reader,
    Reading, RestoreMode, ScrubConfig, SeriesId, SeriesInfo, SeriesSpec, Store, StoreConfig,
    Timestamp, View, Window, WindowResult,
};
use kvik_files::desc::kind;
use kvik_log::batch::SegmentIdentity;
use kvik_log::name::SegmentName;
use kvik_log::store::{LOG_DIR, read_descriptor};
use kvik_sink::S3Sink;
use kvik_sink::fake::FakeBucket;

use crate::common::durable::gauge;
use crate::common::{at, start};

pub const KEY: [u8; 32] = [7; 32];

/// The longest any wait lasts: a release is tried again only every 60 s of real time, and one may take several tries.
pub const PATIENCE: Duration = Duration::from_secs(420);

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
pub fn wait<T>(what: &str, on_failure: impl Fn() -> String, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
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
        block_on(Store::restore_in(
            self.dir(name),
            sink.clone(),
            Encryption::Key(key),
            mode,
            self.env(),
        ))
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

pub fn attach(s: &Store, sink: &Arc<S3Sink>) -> Result<(), BackupError> {
    block_on(s.attach_backup(sink.clone(), Encryption::Key(KEY)))
}

/// Waits until everything through `p` is backed up and neither the uploads nor the chunk job have moved for two
/// seconds. One record stays queued at rest (Q-10521).
pub fn at_rest(s: &Store, p: Position) {
    let mut since = Instant::now();
    let mut last = None;
    wait(
        &format!("rest, backed up through {p}"),
        || state(s),
        || {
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
            let done = st.backup.queued_files == 0
                && st.backup.queued_records <= 1
                && st.backup.backed_up_through >= Some(p);
            if !done {
                since = Instant::now();
            }
            (since.elapsed() >= Duration::from_secs(2)).then_some(())
        },
    );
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

pub fn segments_in(b: &FakeBucket, store_id: [u8; 16]) -> BTreeSet<(u32, u64)> {
    copies(b, store_id, kind::LOG_SEGMENT)
}

/// What a store reads up to a position.
#[derive(Debug, PartialEq)]
pub struct Reads {
    registry: Vec<SeriesInfo>,
    facts: Vec<(SeriesId, &'static str, Vec<Fact>)>,
    windows: Vec<(SeriesId, WindowResult)>,
    losses: Vec<LossReport>,
}

impl Reads {
    /// Reads `ids` in each view, as of `cut` and as of `time` among them. Nothing of `ids` may lie above `up_to`.
    pub fn of(
        r: &Reader,
        ids: &[SeriesId],
        up_to: Position,
        cut: Position,
        time: Timestamp,
    ) -> Self {
        let mut facts = Vec::new();
        for &id in ids {
            for (label, view) in [
                ("current", View::Current),
                ("history", View::History),
                ("as of", View::AsOf(cut)),
                ("as of time", View::AsOfTime(time)),
            ] {
                let got: Vec<Fact> = r
                    .facts(id, at(-1_000_000)..at(1_000_000), view)
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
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

pub fn healthy(s: &Store) -> bool {
    matches!(s.health(), Health::Ok)
}
