use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use kvik_log::fs::{FaultOp, Fs};
use kvik_tree::part::Part;
use kvik_tree::root::Root;
use kvik_tree::set::{Key, Seen, visible};
use kvik_tree::write::{DIR, folded_levels, part_name, read_file, root_name};
use kvik_tree::{LEVELS, Node, Value as TreeValue, fold};

use crate::config::{LogConfig, StoreConfig, TreeConfig};
use crate::durable::completion::Emitted;
use crate::durable::{Writer, lock, windows};
use crate::env::{Env, ManualClock, MemFs};
use crate::health::{Health, Reason};
use crate::series::{Kind, ParameterChange, RetentionClass, SeriesSpec, ValueType};
use crate::types::{Intent, Quality, Reading, SeriesId, Value};

pub(super) struct Store {
    pub(super) fs: MemFs,
    pub(super) clock: ManualClock,
    pub(super) dir: PathBuf,
    pub(super) w: Arc<Writer>,
    pub(super) id: SeriesId,
    /// The current readings: `t` to value, `None` for bad quality.
    pub(super) current: BTreeMap<i64, Option<f64>>,
    /// Whether every open gives the tree job to the test to step (Q-2880).
    hand: bool,
}

pub(super) fn open(fs: &MemFs, clock: &ManualClock, dir: &Path) -> Arc<Writer> {
    open_with(fs, clock, dir, true)
}

pub(super) fn open_with(fs: &MemFs, clock: &ManualClock, dir: &Path, tree: bool) -> Arc<Writer> {
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(fs.clone());
    env.background_timers = false;
    let config = StoreConfig::new(dir, "Etc/UTC")
        .create_if_missing(true)
        .tree(TreeConfig::default().enabled(tree))
        .log(LogConfig {
            // The least segment: the memory filesystem zero-fills and copies a whole segment at each open and sync.
            segment_size: 16 << 20,
            ..LogConfig::default()
        })
        .env(env);
    crate::durable::LOG_SKEW.set(Some(skew()));
    let w = Writer::open(&config);
    crate::durable::LOG_SKEW.set(None);
    w.unwrap()
}

/// [`open_with`] with a tree job that only the test steps before its stop, started here at once as `kvik-maint` starts
/// it on an idle machine (Q-2880).
pub(super) fn open_hand(fs: &MemFs, clock: &ManualClock, dir: &Path) -> Arc<Writer> {
    super::job::HAND_STEPPED_AT_OPEN.set(true);
    let w = open_with(fs, clock, dir, true);
    super::job::HAND_STEPPED_AT_OPEN.set(false);
    let synced = w.log().as_ref().unwrap().sync_mark().unwrap();
    w.tree.as_ref().unwrap().step(synced, Duration::ZERO, false);
    w
}

thread_local! {
    static LATER: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::from_secs(1 << 31)) };
    static SKEW: Arc<std::sync::atomic::AtomicU64> = Arc::default();
}

/// A step time for a test that steps a job itself, `by` after the last, far after any the maintenance thread uses.
pub(super) fn later(by: Duration) -> Duration {
    LATER.with(|n| {
        n.set(n.get() + by);
        n.get()
    })
}

/// This test thread's addition to the log's monotonic clock, shared by every writer it opens.
pub(super) fn skew() -> Arc<std::sync::atomic::AtomicU64> {
    SKEW.with(Arc::clone)
}

/// The bound on a wait for the tree job: it only catches a hang, since a checkpoint is due every interval.
pub(super) const HANG: Duration = Duration::from_secs(300);

/// Moves the wall clock and the log's monotonic clock, on which the job steps, by one interval and waits until the job
/// has stepped at the new time, so a test sees each step's outcome however slowly the job thread runs.
pub(super) fn step_job(st: &Store, deadline: Instant) {
    step_job_within(st, 0, deadline);
}

/// [`step_job`], waiting only until the job has stepped at most `lead` intervals behind the new time.
pub(super) fn step_job_within(st: &Store, lead: u32, deadline: Instant) {
    let job = st.w.tree.clone().expect("a tree job");
    let step = Duration::from_secs(16 * 60);
    st.clock.advance(step);
    skew().fetch_add(
        u64::try_from(step.as_nanos()).unwrap(),
        std::sync::atomic::Ordering::SeqCst,
    );
    let at = st.clock.wall().0 - i64::try_from((step * lead).as_nanos()).unwrap();
    while job.stepped_wall() < at {
        assert!(
            Instant::now() < deadline,
            "no job step: {:?}",
            st.w.health()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(super) fn wait(e: Emitted) {
    if let Emitted::Queued(mut q) = e {
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(r) = q.poll(&mut cx) {
                q.finish(r).unwrap();
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Store {
    pub(super) fn new(name: &str) -> Self {
        Store::new_with(name, true)
    }

    /// A store whose tree job only the test steps before its stop, in this open and every reopen (Q-2880).
    pub(super) fn new_hand(name: &str) -> Self {
        Store::new_in(name, true, true)
    }

    pub(super) fn new_with(name: &str, tree: bool) -> Self {
        Store::new_in(name, tree, false)
    }

    fn new_in(name: &str, tree: bool, hand: bool) -> Self {
        let fs = MemFs::new();
        let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
        let dir = PathBuf::from(format!("tree-unit/{name}"));
        let w = if hand {
            open_hand(&fs, &clock, &dir)
        } else {
            open_with(&fs, &clock, &dir, tree)
        };
        let spec = SeriesSpec::new(
            "a/b/c",
            Kind::Gauge {
                value: ValueType::F64,
            },
            "W",
        )
        .expected_interval(Duration::from_secs(5));
        let id = w.define(&spec).unwrap();
        Store {
            fs,
            clock,
            dir,
            w,
            id,
            current: BTreeMap::new(),
            hand,
        }
    }

    pub(super) fn reopen(&mut self) {
        self.reopen_with(true);
    }

    pub(super) fn reopen_with(&mut self, tree: bool) {
        self.w = if self.hand && tree {
            open_hand(&self.fs, &self.clock, &self.dir)
        } else {
            open_with(&self.fs, &self.clock, &self.dir, tree)
        };
    }

    /// Emits readings `(seconds before now, value)`, `None` as bad quality.
    pub(super) fn emit(&mut self, intent: Intent, readings: &[(u64, Option<f64>)]) {
        let now = self.clock.wall();
        let rs: Vec<Reading> = readings
            .iter()
            .map(|&(ago, v)| {
                let mut r = Reading::new(
                    self.id,
                    crate::time::Timestamp(now.0 - ago as i64 * 1_000_000_000),
                    Value::F64(v.unwrap_or(0.0)),
                );
                if v.is_none() {
                    r.quality = Quality::Bad;
                }
                r
            })
            .collect();
        wait(self.w.emit(&rs, intent, true).unwrap());
        for (r, &(_, v)) in rs.iter().zip(readings) {
            self.current.insert(r.t.0, v);
        }
    }

    /// A clean shutdown once the store's reader has read up to the mark, so that it checkpoints (Q-1950, Q-2580),
    /// after a first interval step if the job has not had one (no tree starts at a stop).
    pub(super) fn stop(&self) {
        self.w.reader().unwrap();
        if let Some(job) = self.w.tree.as_ref() {
            job.step_unstarted(self.synced(), later(Duration::ZERO));
        }
        self.read_now();
        self.w.shutdown().unwrap();
    }

    /// Opens the store's reader and reads up to the mark, as a process serving reads has.
    pub(super) fn read_now(&self) {
        self.w.reader().unwrap().with_latest(|_| Ok(())).unwrap();
    }

    /// The log's mark, synced now: a start must be given it, as `kvik-maint` does.
    pub(super) fn synced(&self) -> kvik_log::writer::Position {
        self.w.log().as_ref().unwrap().sync_mark().unwrap()
    }

    pub(super) fn params(&self) -> kvik_tree::Params {
        let d = lock(&self.w.decider);
        let s = d.registry.get(self.id.0).unwrap();
        crate::fold::node_params(&windows::params(&s.def))
    }
}

/// Whether `name` is a published root, not the job's in-flight `.tmp` of one.
pub(super) fn is_root(name: &str) -> bool {
    name.starts_with("root-") && name.ends_with(".kvr")
}

/// The newest root on disk, and the visible state of the parts it lists.
pub(super) fn tree_state(fs: &MemFs, dir: &Path) -> (Root, BTreeMap<Key, Seen>) {
    let tree = dir.join(DIR);
    let newest = fs
        .read_dir(&tree)
        .unwrap()
        .into_iter()
        .filter(|e| is_root(&e.name))
        .map(|e| e.name)
        .max()
        .expect("a root");
    let root = Root::decode(&read_file(fs, &tree.join(newest)).unwrap()).unwrap();
    let parts: Vec<Part> = root
        .parts
        .iter()
        .map(|r| {
            let path = tree.join(part_name(root.header.generation, r.file_id));
            Part::decode(&read_file(fs, &path).unwrap()).unwrap()
        })
        .collect();
    let vis = visible(&root, &parts).unwrap();
    (root, vis)
}

/// T1 against the readings the test emitted: every non-empty span of the folded levels, and nothing else.
pub(super) fn assert_t1(
    p: &kvik_tree::Params,
    series: u32,
    current: &BTreeMap<i64, Option<f64>>,
    vis: &BTreeMap<Key, Seen>,
) {
    let mut want: BTreeMap<(u8, i64), Node> = BTreeMap::new();
    for l in folded_levels(&LEVELS) {
        let mut spans: Vec<i64> = current.keys().map(|t| t - t.rem_euclid(l.width)).collect();
        spans.dedup();
        for s in spans {
            let readings: Vec<(i64, TreeValue)> = current
                .range(s..s + l.width)
                .filter_map(|(&t, v)| v.map(|v| (t, TreeValue::F64(v))))
                .collect();
            let n = fold(p, s, s + l.width, &readings);
            if !n.is_empty() {
                want.insert((l.id, s), n);
            }
        }
    }
    let got: BTreeMap<(u8, i64), Node> = vis
        .iter()
        .filter(|((s, _, _), _)| *s == u64::from(series))
        .map(|(&(_, l, start), seen)| ((l, start), seen.node.clone().expect("a node")))
        .collect();
    assert_eq!(got, want);
}

pub(super) fn history(st: &mut Store) {
    let normal: Vec<(u64, Option<f64>)> = (0..120u64)
        .map(|k| (7_300 - k * 61, (k % 9 != 4).then_some(k as f64 / 4.0)))
        .collect();
    st.emit(Intent::Normal, &normal);
    st.emit(
        Intent::Revise,
        &[
            (7_300 - 61, Some(99.0)),
            (7_300 - 4 * 61, Some(1.5)),
            (7_300 - 5 * 61, None),
        ],
    );
    st.emit(Intent::Normal, &[(6_000, Some(-3.0)), (30, Some(2.0))]);
}

#[test]
fn a_clean_shutdown_brings_every_dirty_quarter_hour_up_to_the_mark() {
    let mut st = Store::new("shutdown");
    history(&mut st);
    let p = st.params();
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(root.checkpoint.sequence > 0);
    assert_eq!(root.floor, 0);
    assert!(
        vis.values()
            .all(|s| s.as_of.sequence > 0 && s.as_of <= root.checkpoint)
    );
    assert_t1(&p, st.id.0, &st.current, &vis);
    assert!(vis.keys().any(|k| k.1 == 1) && vis.keys().any(|k| k.1 == 2));
}

#[test]
fn a_clean_shutdown_with_the_reader_unopened_leaves_k_and_the_next_start_refills() {
    let mut st = Store::new("unread");
    history(&mut st);
    let p = st.params();
    st.stop();
    let (first, _) = tree_state(&st.fs, &st.dir);
    st.reopen();
    st.emit(Intent::Normal, &[(7_000, Some(5.0)), (5, Some(6.0))]);
    st.w.shutdown().unwrap();
    assert!(
        lock(&st.w.reader).is_none(),
        "the shutdown opened no reader"
    );
    let (unread, _) = tree_state(&st.fs, &st.dir);
    assert_eq!(
        unread.checkpoint, first.checkpoint,
        "no checkpoint without a reader"
    );
    st.reopen();
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(root.checkpoint > first.checkpoint);
    assert_t1(&p, st.id.0, &st.current, &vis);
}

#[test]
fn a_restart_continues_the_root_and_late_readings_recompute_their_quarter_hours() {
    let mut st = Store::new("restart");
    history(&mut st);
    let p = st.params();
    st.stop();
    let (first, _) = tree_state(&st.fs, &st.dir);
    st.clock.advance(Duration::from_secs(600));
    st.reopen();
    st.emit(Intent::Normal, &[(7_000, Some(5.0)), (5, Some(6.0))]);
    st.emit(Intent::Revise, &[(6_600, Some(7.0))]);
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(root.seq > first.seq && root.checkpoint > first.checkpoint);
    assert_t1(&p, st.id.0, &st.current, &vis);
}

/// Another process finds the files after this one stopped without a checkpoint: its start refills the dirty set from
/// the log above K (`dirty_from_log`).
#[test]
fn a_start_after_a_stop_refills_the_dirty_set_from_the_log_above_k() {
    let mut st = Store::new("stopped");
    history(&mut st);
    let p = st.params();
    st.stop();
    st.reopen();
    st.emit(Intent::Normal, &[(7_100, Some(8.0)), (3, Some(9.0))]);
    st.emit(Intent::Revise, &[(30, Some(10.0))]);
    let copy = st.fs.snapshot();
    st.stop();
    let w = open(&copy, &st.clock, &st.dir);
    w.reader().unwrap();
    let synced = w.log().as_ref().unwrap().sync_mark().unwrap();
    w.tree
        .as_ref()
        .unwrap()
        .step(synced, later(Duration::ZERO), false);
    w.shutdown().unwrap();
    let (_, vis) = tree_state(&copy, &st.dir);
    assert_t1(&p, st.id.0, &st.current, &vis);
}

#[test]
fn a_retirement_stops_the_tree_serving_the_series_and_a_retention_change_does_not() {
    let mut st = Store::new("floors");
    history(&mut st);
    let id = st.id;
    let change = ParameterChange {
        retention: Some(RetentionClass::Diagnostic {
            period: Duration::from_secs(86_400 * 40),
        }),
        ..ParameterChange::default()
    };
    st.w.set_parameters(id, &change).unwrap();
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(
        root.floors.is_empty(),
        "a retention class changes no node (Q-1428)"
    );
    assert!(!vis.is_empty());
    st.reopen();
    st.emit(Intent::Normal, &[(2, Some(4.0))]);
    let t_r = st.clock.wall();
    st.w.retire(id, t_r).unwrap();
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    let tree = st.dir.join(DIR);
    for r in root.parts.iter().filter(|r| r.seq == root.seq) {
        let path = tree.join(part_name(root.header.generation, r.file_id));
        let part = Part::decode(&read_file(&st.fs, &path).unwrap()).unwrap();
        assert!(
            part.runs.iter().all(|x| x.series != u64::from(id.0)),
            "no node of a series being rebuilt is written"
        );
    }
    assert_eq!(root.floors.len(), 1);
    assert!(root.floors[0].rebuilding && root.floors[0].series == u64::from(id.0));
    assert!(
        vis.is_empty(),
        "the series is not served until it is rebuilt"
    );
}

#[test]
fn an_interval_checkpoint_opens_the_stores_reader_and_writes_a_root() {
    let mut st = Store::new("interval");
    st.emit(Intent::Normal, &[(10, Some(1.0)), (5, Some(2.0))]);
    assert!(lock(&st.w.reader).is_none());
    let deadline = Instant::now() + HANG;
    loop {
        step_job(&st, deadline);
        let tree = st.dir.join(DIR);
        let rooted = st
            .fs
            .read_dir(&tree)
            .is_ok_and(|es| es.iter().any(|e| e.name.ends_with(".kvt")));
        if rooted && st.w.tree.as_ref().unwrap().behind().is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "no interval checkpoint");
    }
    assert!(
        lock(&st.w.reader).is_some(),
        "the job opened the store's reader"
    );
    st.w.shutdown().unwrap();
}

#[test]
fn a_shutdown_step_that_takes_no_checkpoint_does_not_count_as_one() {
    // Hand-stepped (Q-2880): a start or interval step by `kvik-maint` after the define opens the reader.
    let mut st = Store::new_hand("skipped");
    let job = st.w.tree.clone().unwrap();
    assert!(job.started() && job.in_hand().is_none());
    st.emit(Intent::Normal, &[(10, Some(1.0))]);
    st.w.shutdown().unwrap();
    assert!(lock(&st.w.reader).is_none());
    let far = Duration::from_secs(1 << 30);
    job.step(kvik_log::writer::Position::default(), far, true);
    let behind = job
        .behind()
        .expect("tree_behind after intervals without a checkpoint");
    assert!(behind.starts_with("no checkpoint for "), "{behind}");
    drop(st);
    job.step(kvik_log::writer::Position::default(), far, false);
    assert_eq!(
        job.behind().as_deref(),
        Some("tree reader: none"),
        "an interval step with no store to read fails"
    );
}

#[test]
fn a_store_with_series_and_no_tree_starts_a_tree_that_covers_nothing() {
    let mut st = Store::new("untreed");
    history(&mut st);
    st.stop();
    let tree = st.dir.join(DIR);
    for e in st.fs.read_dir(&tree).unwrap() {
        st.fs.remove_file(&tree.join(&e.name)).unwrap();
    }
    st.reopen();
    st.stop();
    let (root, _) = tree_state(&st.fs, &st.dir);
    // `kvik-maint` may run the backfill before the stop; only a rebuilt part covers.
    let backfilled = root
        .parts
        .iter()
        .any(|p| p.class == kvik_tree::part::Class::Rebuilt);
    assert!(
        root.covered.is_empty() || backfilled,
        "not fresh: covered until backfill (Q-1834, Q-1951)"
    );
}

#[test]
fn failing_tree_writes_degrade_health_with_tree_behind_and_never_stop_ingest() {
    let mut st = Store::new("behind");
    st.emit(Intent::Normal, &[(10, Some(1.0))]);
    for _ in 0..64 {
        st.fs
            .fail_nth(FaultOp::Create, "/tree/", 0, std::io::ErrorKind::Other);
    }
    let deadline = Instant::now() + HANG;
    let behind = loop {
        step_job(&st, deadline);
        let reasons = match st.w.health() {
            Health::Degraded { reasons } => reasons,
            _ => Vec::new(),
        };
        if let Some(r) = reasons
            .into_iter()
            .find(|r| matches!(r, Reason::TreeBehind { .. }))
        {
            break r;
        }
        assert!(Instant::now() < deadline, "no tree_behind");
    };
    assert!(
        behind.to_string().starts_with("summary tree behind: "),
        "{behind}"
    );
    st.emit(Intent::Normal, &[(5, Some(2.0))]);
    assert!(st.fs.read(&st.dir.join(DIR).join(root_name(1))).is_none());
    st.w.shutdown().unwrap();
}

#[test]
fn an_interval_checkpoint_after_a_commit_above_the_synced_mark_succeeds() {
    let mut st = Store::new("unsynced");
    st.emit(Intent::Normal, &[(10, Some(1.0))]);
    let r = st.w.reader().unwrap();
    st.clock.advance(Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(300));
    st.emit(Intent::Normal, &[(1, Some(2.0))]);
    let synced = st.w.log().as_ref().unwrap().stats().mark_synced;
    let v = r.snapshot().unwrap();
    assert!(
        v.cut().durable > synced,
        "the commit is above the synced mark"
    );
    let _ = r.end(v);
    let job = st.w.tree.clone().unwrap();
    job.step(synced, Duration::from_secs(1 << 30), false);
    assert_eq!(job.behind(), None);
    st.w.shutdown().unwrap();
}

fn emit_at(st: &Store, t: i64) {
    let r = Reading::new(st.id, crate::time::Timestamp(t), Value::F64(1.0));
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        st.w.emit(&[r], Intent::Normal, true).map(wait)
    }));
    assert!(out.is_ok(), "emit panicked at {t}");
}

#[test]
fn a_reading_at_the_least_instants_is_taken_and_checkpointed() {
    let st = Store::new("least");
    emit_at(&st, i64::MIN + 1);
    emit_at(&st, i64::MIN);
    st.stop();
}

#[test]
fn a_reading_at_the_greatest_instant_is_taken_and_checkpointed() {
    checkpoint_near_an_end("greatest", &[i64::MAX, i64::MAX - QUARTER_NS]);
}

#[test]
fn a_reading_in_the_last_partial_day_leaves_the_tree_and_a_root_is_published() {
    checkpoint_near_an_end(
        "last-day",
        &[LAST_DAY_NS - QUARTER_NS, i64::MAX - QUARTER_NS],
    );
}

const QUARTER_NS: i64 = kvik_tree::set::QUARTER;
const FIRST_QUARTER: i64 = i64::MIN + (QUARTER_NS - i64::MIN.rem_euclid(QUARTER_NS));
const FIRST_DAY_NS: i64 =
    i64::MIN + (kvik_tree::set::DAY - i64::MIN.rem_euclid(kvik_tree::set::DAY));
const LAST_DAY_NS: i64 = i64::MAX - i64::MAX.rem_euclid(kvik_tree::set::DAY);

/// Emits at each of `ts`, stops, and checks the published root against T1 over the readings in whole UTC days: the
/// partial days at either end leave the tree (Q-4163, Q-4200).
fn checkpoint_near_an_end(name: &str, ts: &[i64]) {
    checkpoint_near_an_end_in(Store::new(name), ts);
}

fn checkpoint_near_an_end_in(st: Store, ts: &[i64]) {
    for &t in ts {
        emit_at(&st, t);
    }
    let p = st.params();
    st.stop();
    assert!(
        !matches!(st.w.health(), Health::Degraded { .. }),
        "{:?}",
        st.w.health()
    );
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(root.checkpoint.sequence > 0, "a checkpoint is published");
    assert!(
        root.parts
            .iter()
            .all(|r| r.period_start.rem_euclid(kvik_tree::set::DAY) == 0),
        "every part period is a UTC day"
    );
    let kept: BTreeMap<i64, Option<f64>> = ts
        .iter()
        .filter(|&&t| (FIRST_DAY_NS..LAST_DAY_NS).contains(&t))
        .map(|&t| (t, Some(1.0)))
        .collect();
    assert_t1(&p, st.id.0, &kept, &vis);
}

#[test]
fn a_reading_in_the_first_whole_quarter_hour_leaves_the_tree() {
    checkpoint_near_an_end("first-quarter", &[FIRST_QUARTER + QUARTER_NS]);
}

#[test]
fn a_reading_in_the_first_whole_day_is_checkpointed() {
    checkpoint_near_an_end("first-day", &[FIRST_DAY_NS + QUARTER_NS]);
}

/// The maintenance thread has not started the files by the stop, as on a loaded machine.
#[test]
#[ignore = "Q-7160: the start's scan publishes other nodes than the dirty set"]
fn a_stop_before_the_maintenance_thread_starts_the_files_checkpoints_the_same_root() {
    super::job::HAND_STEPPED_AT_OPEN.set(true);
    let st = Store::new("unstarted");
    super::job::HAND_STEPPED_AT_OPEN.set(false);
    checkpoint_near_an_end_in(st, &[FIRST_QUARTER, FIRST_DAY_NS + QUARTER_NS]);
}

#[test]
fn a_series_on_both_sides_of_the_first_whole_day_checkpoints_in_one_root() {
    checkpoint_near_an_end("both-sides", &[FIRST_QUARTER, FIRST_DAY_NS + QUARTER_NS]);
}

fn step_at(st: &Store, hours: u64) {
    let job = st.w.tree.clone().unwrap();
    job.step(
        kvik_log::writer::Position::default(),
        Duration::from_secs((1 << 30) + hours * 3_600),
        false,
    );
    assert_eq!(job.behind(), None);
}

fn found_loss(st: &Store, first: u64, last: u64) {
    use crate::health::{LossCause, LossKind, LossReport, MarkState};
    use crate::types::Position;
    let g = st.w.log().as_ref().unwrap().stats().durable.generation;
    let report = LossReport {
        identity: Position::new(g, first),
        kind: LossKind::DataLost,
        cause: LossCause::Corruption,
        first: Some(Position::new(g, first)),
        last: Some(Position::new(g, last)),
        file_id: Some(1),
        bytes: 1,
        readable_commit_blocks: 0,
        mark_state: MarkState::Readable,
        boot_id: None,
        commit_time_before: None,
        commit_time_after: None,
        cursors_missing: Vec::new(),
        recorded: false,
        acknowledged: false,
        absorbed: Vec::new(),
    };
    let at = |sequence| kvik_log::writer::Position {
        generation: g,
        sequence,
    };
    st.w.latch.note(&[crate::durable::loss::Find {
        report,
        file_id: 1,
        span: (0, 1),
        closed: (at(first), at(last)),
    }]);
}

#[test]
fn a_loss_found_while_running_discards_the_tree_once() {
    let mut st = Store::new_hand("loss-once");
    st.emit(Intent::Normal, &[(10, Some(1.0))]);
    st.w.reader().unwrap();
    step_at(&st, 0);
    let (first, _) = tree_state(&st.fs, &st.dir);
    assert!(!first.parts.is_empty());
    found_loss(&st, 1, 1);
    st.emit(Intent::Normal, &[(5, Some(2.0))]);
    step_at(&st, 1);
    let (discarded, _) = tree_state(&st.fs, &st.dir);
    assert!(discarded.floor > first.seq, "the loss raised the floor");
    st.emit(Intent::Normal, &[(4, Some(3.0))]);
    step_at(&st, 2);
    let (next, _) = tree_state(&st.fs, &st.dir);
    assert!(next.seq > discarded.seq);
    assert_eq!(
        next.floor, discarded.floor,
        "the same loss discards nothing again"
    );
    assert!(!next.parts.is_empty());
    st.w.shutdown().unwrap();
}

#[test]
fn a_store_with_facts_and_no_tree_starts_without_marking_its_log() {
    let mut st = Store::new("no-pass");
    for _ in 0..3 {
        st.emit(Intent::Normal, &[(10, Some(1.0)), (5, Some(2.0))]);
        st.clock.advance(Duration::from_secs(86_400));
    }
    st.stop();
    let tree = st.dir.join(DIR);
    for e in st.fs.read_dir(&tree).unwrap() {
        st.fs.remove_file(&tree.join(&e.name)).unwrap();
    }
    st.reopen();
    st.stop();
    let (root, _) = tree_state(&st.fs, &st.dir);
    assert!(root.checkpoint.sequence > 0, "K moved to the cut");
    assert!(root.parts.is_empty(), "{} parts", root.parts.len());
    assert!(root.floors.is_empty(), "{} floors", root.floors.len());
}

#[test]
fn an_idle_store_writes_no_root_at_its_intervals() {
    let mut st = Store::new_hand("idle");
    st.emit(Intent::Normal, &[(10, Some(1.0))]);
    st.w.reader().unwrap();
    step_at(&st, 0);
    let (first, _) = tree_state(&st.fs, &st.dir);
    for h in 1..4 {
        step_at(&st, h);
    }
    let (last, _) = tree_state(&st.fs, &st.dir);
    assert_eq!(last.seq, first.seq);
    st.emit(Intent::Normal, &[(5, Some(2.0))]);
    step_at(&st, 4);
    assert!(tree_state(&st.fs, &st.dir).0.seq > first.seq);
    st.w.shutdown().unwrap();
}

#[test]
fn a_shutdown_before_the_first_step_with_no_reader_open_does_not_start_the_tree() {
    let fs = MemFs::new();
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock);
    env.fs = Arc::new(fs.clone());
    let dir = PathBuf::from("tree-unit/no-start");
    let job = super::Job::new(super::job::Parts {
        dir: dir.clone(),
        env,
        latch: Arc::default(),
        recorded: Vec::new(),
        id: kvik_tree::write::Identity {
            generation: 1,
            reset: Default::default(),
            store_id: [0; 16],
        },
        fresh: false,
        dirty: Arc::default(),
    });
    job.readers(Box::new(|_| Ok(None)));
    fs.create_dir_all(&dir.join(DIR)).unwrap();
    drop(
        fs.open(
            &dir.join(DIR).join("x.tmp"),
            kvik_log::fs::OpenMode::CreateNew,
        )
        .unwrap(),
    );
    assert_eq!(job.step(Default::default(), Duration::ZERO, true), None);
    assert!(fs.read(&dir.join(DIR).join("x.tmp")).is_some());
    assert_eq!(job.behind(), None);
    job.step(Default::default(), Duration::ZERO, false);
    assert!(
        fs.read(&dir.join(DIR).join("x.tmp")).is_none(),
        "an interval step starts it"
    );
}

#[test]
fn a_call_whose_outcome_is_unknown_keeps_its_pairs_marked() {
    let st = Store::new_hand("unknown");
    assert_eq!(st.w.dirty.len(), 0);
    // Only the call's own sync: another sync failing first (the segment created ahead, a mark sync) turns the store
    // read-only, and the call then ends as not committed, which unmarks its pairs (Q-3400).
    st.fs.fail_nth(
        FaultOp::Sync,
        "/log/00000000-0000000000000001.open",
        0,
        std::io::ErrorKind::Other,
    );
    let r = Reading::new(st.id, st.clock.wall(), Value::F64(1.0));
    let Ok(Emitted::Queued(mut q)) = st.w.emit(&[r], Intent::Normal, true) else {
        panic!("the call is queued");
    };
    let mut cx = Context::from_waker(Waker::noop());
    let out = loop {
        if let Poll::Ready(r) = q.poll(&mut cx) {
            break r;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    assert!(
        matches!(out, Err(kvik_log::writer::CommitError::OutcomeUnknown)),
        "{out:?}"
    );
    assert_eq!(st.w.dirty.len(), 1);
}

#[test]
fn a_node_changing_entry_committed_under_the_decision_lock_marks_its_series() {
    let st = Store::new("held");
    let t_r = st.clock.wall().0;
    st.w.commit_entry_held(
        &mut lock(&st.w.decider),
        kvik_log::entries::Entry::Retirement { id: st.id.0, t_r },
    )
    .unwrap();
    assert!(st.w.dirty.take().1.contains(&st.id.0));
    st.w.shutdown().unwrap();
}

#[test]
fn with_the_tree_off_the_dirty_set_stays_empty_and_nothing_is_written_under_tree() {
    let mut st = Store::new_with("off", false);
    assert!(st.w.tree.is_none());
    for round in 0..40u64 {
        history(&mut st);
        st.emit(Intent::Revise, &[(7_300 - round * 61, Some(round as f64))]);
        st.clock.advance(Duration::from_secs(97));
    }
    let id = st.id;
    st.w.retire(id, st.clock.wall()).unwrap();
    let t_r = st.clock.wall().0;
    st.w.commit_entry_held(
        &mut lock(&st.w.decider),
        kvik_log::entries::Entry::Retirement { id: id.0, t_r },
    )
    .unwrap();
    st.w.reader().unwrap();
    assert_eq!(st.w.dirty.len(), 0);
    assert!(
        st.w.dirty.take().1.is_empty(),
        "no series marked for rebuild"
    );
    st.stop();
    assert_eq!(st.fs.read_dir(&st.dir.join(DIR)).unwrap(), Vec::new());
}

#[test]
fn a_tree_exactly_stretch_max_behind_is_within_the_stretch_and_one_more_is_past_it() {
    use super::read::past_stretch;
    use kvik_log::writer::Position;
    let at = |sequence| Position {
        generation: 0,
        sequence,
    };
    assert!(!past_stretch(at(10), at(7), 3));
    assert!(past_stretch(at(11), at(7), 3));
    assert!(
        !past_stretch(at(5), at(7), 0),
        "a checkpoint ahead is never behind"
    );
}

#[test]
fn a_node_changing_entry_whose_outcome_is_unknown_keeps_its_series_marked_through_a_checkpoint_above_it()
 {
    let st = Store::new("held-unknown");
    // Only the entry's own sync: `kvik-maint` may still be creating the next segment, whose sync must not fail
    // first and turn the store read-only before the entry is offered.
    st.fs.fail_nth(
        FaultOp::Sync,
        "/log/00000000-0000000000000001.open",
        0,
        std::io::ErrorKind::Other,
    );
    let t_r = st.clock.wall().0;
    let r = st.w.commit_entry_held(
        &mut lock(&st.w.decider),
        kvik_log::entries::Entry::Retirement { id: st.id.0, t_r },
    );
    assert!(r.is_err(), "the sync failed");
    let (_, series) = st.w.dirty.take();
    let top = kvik_log::writer::Position {
        generation: u32::MAX,
        sequence: u64::MAX - 1,
    };
    st.w.dirty.cleared(&[], &series, top);
    assert!(st.w.dirty.take().1.contains(&st.id.0));
}

/// The stop checkpoint's work-memory high water: the job starts at the open, before any fact, so both stores end on the
/// same interleaving (Q-3221).
fn backlog_high_water(name: &str, days: u64) -> usize {
    let mut st = Store::new_hand(name);
    for d in 0..days {
        let rs: Vec<(u64, Option<f64>)> = (0..1_440u64)
            .map(|m| (days * 86_400 - d * 86_400 - m * 60, Some((m % 13) as f64)))
            .collect();
        st.emit(Intent::Normal, &rs);
    }
    st.stop();
    st.w.tree.as_ref().unwrap().work_high()
}

#[test]
fn a_checkpoints_work_memory_reads_facts_a_day_at_a_time_whatever_the_backlog() {
    let (two, six) = (
        backlog_high_water("work-two", 2),
        backlog_high_water("work-six", 6),
    );
    assert!(two > 0 && six <= kvik_tree::write::WORK_MEMORY);
    assert!(
        six < two + two / 4,
        "high water {six} B at 6 days against {two} B at 2"
    );
}
