//! `settle` (Q-3450, S-1 to S-3) and the one-pass checkpoint walk.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kvik_log::fs::Fs;
use kvik_log::writer::Position as LogPos;
use kvik_tree::LEVELS;
use kvik_tree::write::{DIR, folded_levels};
use proptest::prelude::*;

use super::Job;
use super::job::{CAP_WINDOW, CAP_WORK, INTERVAL, STEP_WORK, Unsettled};
use super::tests::{assert_t1, later, open_hand, tree_state, wait};
use crate::durable::pause::{Gate, Point};
use crate::durable::{Writer, lock, windows};
use crate::env::{ManualClock, MemFs};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::time::Timestamp;
use crate::types::{Intent, Quality, Reading, SeriesId, Value};

mod exits;

const DAY_S: u64 = 86_400;

/// [`open_hand`] with its first step limited to one unit, so that a backlog is left for the test.
fn open_one_unit(fs: &MemFs, clock: &ManualClock, dir: &std::path::Path) -> Arc<Writer> {
    super::job::UNITS_AT_OPEN.set(Some(STEP_WORK));
    let w = open_hand(fs, clock, dir);
    super::job::UNITS_AT_OPEN.set(None);
    w
}

struct Rig {
    fs: MemFs,
    clock: ManualClock,
    dir: PathBuf,
    w: Arc<Writer>,
    ids: Vec<SeriesId>,
    /// Per series id: `t` to value, `None` for bad quality.
    current: BTreeMap<u32, BTreeMap<i64, Option<f64>>>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.w.shutdown();
    }
}

impl Rig {
    /// A store of `n` series with a root, holding one reading each, reopened with its job stepped by the test.
    fn new(name: &str, n: usize) -> Rig {
        let fs = MemFs::new();
        let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
        let dir = PathBuf::from(format!("tree-settle/{name}"));
        let w = open_hand(&fs, &clock, &dir);
        let ids = (0..n)
            .map(|i| {
                let spec = SeriesSpec::new(
                    format!("s/x/{i}"),
                    Kind::Gauge {
                        value: ValueType::F64,
                    },
                    "W",
                )
                .expected_interval(Duration::from_secs(5));
                w.define(&spec).unwrap()
            })
            .collect();
        let mut rig = Rig {
            fs,
            clock,
            dir,
            w,
            ids,
            current: BTreeMap::new(),
        };
        let first: Vec<_> = (0..n).map(|i| (i, 30 * DAY_S, Some(1.0))).collect();
        rig.emit(Intent::Normal, &first);
        rig.read_now();
        rig.w
            .tree
            .as_ref()
            .unwrap()
            .step_unstarted(rig.synced(), later(Duration::ZERO));
        rig.read_now();
        rig.w.shutdown().unwrap();
        rig.w = open_hand(&rig.fs, &rig.clock, &rig.dir);
        rig
    }

    /// Emits `(series index, seconds before now, value)`, `None` as bad quality.
    fn emit(&mut self, intent: Intent, readings: &[(usize, u64, Option<f64>)]) {
        let now = self.clock.wall().0;
        let mut rs: Vec<Reading> = readings
            .iter()
            .map(|&(i, ago, v)| {
                let t = Timestamp(now - ago as i64 * 1_000_000_000);
                let mut r = Reading::new(self.ids[i], t, Value::F64(v.unwrap_or(0.0)));
                if v.is_none() {
                    r.quality = Quality::Bad;
                }
                r
            })
            .collect();
        rs.sort_by_key(|r| (r.t, r.series));
        rs.dedup_by_key(|r| (r.t, r.series));
        for chunk in rs.chunks(4_096) {
            wait(self.w.emit(chunk, intent, true).unwrap());
        }
        for r in &rs {
            let v = (r.quality != Quality::Bad).then(|| match r.value {
                Value::F64(x) => x,
                _ => unreachable!(),
            });
            self.current.entry(r.series.0).or_default().insert(r.t.0, v);
        }
    }

    /// A reading of every series each `every` seconds over the last `days` days, in calls of a slice each.
    fn bulk(&mut self, days: u64, every: u64) {
        let n = self.ids.len();
        let mut ago = days * DAY_S;
        while ago > every {
            let slice: Vec<_> = (0..n)
                .flat_map(|i| {
                    (0..10u64).filter(move |k| k * every < ago).map(move |k| {
                        let a = ago - k * every;
                        (
                            i,
                            a,
                            (a % 7 != 3).then_some(((a / every) % 50) as f64 + i as f64),
                        )
                    })
                })
                .collect();
            self.emit(Intent::Normal, &slice);
            ago = ago.saturating_sub(10 * every);
        }
    }

    fn job(&self) -> Arc<Job> {
        self.w.tree.clone().unwrap()
    }

    fn read_now(&self) {
        self.w.reader().unwrap().with_latest(|_| Ok(())).unwrap();
    }

    fn synced(&self) -> LogPos {
        self.w.log().as_ref().unwrap().sync_mark().unwrap()
    }

    /// The durable cut a reader reads now.
    fn cut(&self) -> LogPos {
        let r = self.w.reader().unwrap();
        let v = r.snapshot().unwrap();
        let k = v.cut().durable;
        let _ = r.end(v);
        k
    }

    /// The files as a crash now leaves them, reopened; the writer here is shut down.
    fn kill(&mut self) {
        let copy = self.fs.snapshot();
        let _ = self.w.shutdown();
        copy.restart();
        self.fs = copy;
        self.w = open_one_unit(&self.fs, &self.clock, &self.dir);
    }

    /// The files as a crash now leaves them, with what the test emitted; the writer here is shut down.
    fn into_base(mut self) -> Base {
        let fs = self.fs.snapshot();
        let _ = self.w.shutdown();
        fs.restart();
        Base {
            fs,
            clock: self.clock.clone(),
            dir: self.dir.clone(),
            ids: std::mem::take(&mut self.ids),
            current: std::mem::take(&mut self.current),
        }
    }

    fn params(&self, id: SeriesId) -> kvik_tree::Params {
        let d = lock(&self.w.decider);
        let s = d.registry.get(id.0).unwrap();
        crate::fold::node_params(&windows::params(&s.def))
    }

    /// T1 over the folded levels for every series.
    fn assert_folded(&self) {
        let levels: Vec<u8> = folded_levels(&LEVELS).iter().map(|l| l.id).collect();
        let (_, vis) = tree_state(&self.fs, &self.dir);
        let vis = vis
            .into_iter()
            .filter(|((_, l, _), _)| levels.contains(l))
            .collect();
        for &id in &self.ids {
            assert_t1(&self.params(id), id.0, &self.current[&id.0], &vis);
        }
    }

    /// [`Rig::assert_folded`] once nothing is left dirty; a run that stopped at its checkpoint leaves nothing either.
    fn assert_folded_through_root(&self) {
        assert_eq!(self.w.dirty.len(), 0);
        self.assert_folded();
    }

    /// Every file under the tree's directory, by name.
    fn tree_files(&self) -> BTreeMap<String, Vec<u8>> {
        let tree = self.dir.join(DIR);
        self.fs
            .read_dir(&tree)
            .unwrap()
            .into_iter()
            .map(|e| {
                let bytes = self.fs.read(&tree.join(&e.name)).unwrap();
                (e.name, bytes)
            })
            .collect()
    }

    fn root_k(&self) -> LogPos {
        tree_state(&self.fs, &self.dir).0.checkpoint
    }

    /// Paced steps, a unit a step, until the checkpoint in hand has published and handed its cut to maintenance.
    fn paced_to_checkpoint(&self) {
        let j = self.job();
        j.unit_cost(Some(STEP_WORK));
        self.read_now();
        let mut now = later(2 * INTERVAL);
        let mut seen = false;
        for _ in 0..100_000 {
            j.step(self.synced(), now, false);
            match j.in_hand() {
                Some("checkpoint") => seen = true,
                Some("maintain") | None if seen => return,
                _ => {}
            }
            now = later(CAP_WINDOW);
        }
        panic!("no checkpoint published");
    }

    /// Paced steps until no task is in hand and nothing is dirty.
    fn paced_to_rest(&self) {
        let j = self.job();
        // Each step runs to rest: a step a unit with the wall clock still makes a checkpoint due every interval,
        // which drops the maintenance in hand before it ends.
        j.unit_cost(None);
        self.read_now();
        let mut now = later(2 * INTERVAL);
        for _ in 0..20_000 {
            j.step(self.synced(), now, false);
            if j.in_hand().is_none() && self.w.dirty.len() == 0 {
                return;
            }
            now = later(CAP_WINDOW);
        }
        panic!(
            "the job never came to rest: {:?} in hand, {} dirty, behind {:?}",
            j.in_hand(),
            self.w.dirty.len(),
            j.behind()
        );
    }
}

/// Closed store files; each [`Base::open`] opens a fresh copy (one writer a directory at a time).
struct Base {
    fs: MemFs,
    clock: ManualClock,
    dir: PathBuf,
    ids: Vec<SeriesId>,
    current: BTreeMap<u32, BTreeMap<i64, Option<f64>>>,
}

impl Base {
    fn open(&self) -> Rig {
        let fs = self.fs.snapshot();
        fs.restart();
        let w = open_one_unit(&fs, &self.clock, &self.dir);
        Rig {
            fs,
            clock: self.clock.clone(),
            dir: self.dir.clone(),
            w,
            ids: self.ids.clone(),
            current: self.current.clone(),
        }
    }
}

/// `n` series with `days` of bulk backlog above their root, closed as a crash leaves them, so that a start scans it.
fn backlog(name: &str, n: usize, days: u64, every: u64) -> Base {
    let mut rig = Rig::new(name, n);
    rig.bulk(days, every);
    rig.emit(Intent::Revise, &[(0, 2 * every + 1, Some(99.0))]);
    rig.into_base()
}

/// The tree's files after `run` on a fresh copy of `base`, checked against T1.
fn files_after(base: &Base, run: impl FnOnce(&Rig)) -> BTreeMap<String, Vec<u8>> {
    let rig = base.open();
    run(&rig);
    rig.assert_folded_through_root();
    rig.tree_files()
}

#[test]
fn one_pass_checkpoints_write_the_bytes_of_series_by_series_ones() {
    let base = backlog("one-pass-bytes", 4, 3, 300);
    for piece in [1, 5, 24, usize::MAX] {
        let run = |per: bool| {
            move |r: &Rig| {
                r.job().set_series_piece(piece);
                r.job().set_per_series(per);
                r.paced_to_rest();
            }
        };
        let one = files_after(&base, run(false));
        let per = files_after(&base, run(true));
        assert_eq!(one, per, "piece {piece}");
    }
}

#[test]
fn one_pass_checkpoints_rewrite_merged_roll_ups_as_series_by_series_ones_do() {
    let mut rig = Rig::new("one-pass-rollups", 3);
    rig.bulk(2, 300);
    rig.job().unit_cost(None);
    rig.paced_to_rest();
    let by = Duration::from_secs(3 * DAY_S);
    rig.clock.advance(by);
    super::tests::skew().fetch_add(
        u64::try_from(by.as_nanos()).unwrap(),
        std::sync::atomic::Ordering::SeqCst,
    );
    rig.paced_to_rest();
    let merged = |r: &Rig| {
        tree_state(&r.fs, &r.dir)
            .1
            .keys()
            .filter(|k| k.1 > 2)
            .count()
    };
    assert!(merged(&rig) > 0, "the merges wrote roll-ups");
    let revised: Vec<_> = (0..3)
        .flat_map(|i| (0..40u64).map(move |k| (i, 4 * DAY_S + k * 2_000 + 7, Some(k as f64))))
        .collect();
    rig.emit(Intent::Revise, &revised);
    let base = rig.into_base();
    let run = |per: bool| {
        move |r: &Rig| {
            r.job().set_series_piece(5);
            r.job().set_per_series(per);
            r.w.settle_tree().unwrap();
        }
    };
    let one = files_after(&base, run(false));
    let per = files_after(&base, run(true));
    assert_eq!(one, per);
}

#[test]
fn a_one_pass_checkpoint_reads_the_backlogs_span_once_for_all_series() {
    let base = backlog("one-pass-lookups", 6, 2, 600);
    let calls = || crate::durable::read::source::EACH_ROW_SPAN.with(std::cell::Cell::get);
    let lookups = |per: bool| {
        let rig = base.open();
        rig.job().set_series_piece(24);
        rig.job().set_per_series(per);
        let before = calls();
        rig.w.settle_tree().unwrap();
        calls() - before
    };
    let (one, per) = (lookups(false), lookups(true));
    assert!(
        one * 5 <= per,
        "{one} ns of event time read in one pass against {per}"
    );
}

#[test]
fn settle_brings_the_root_to_the_cut_at_the_call_and_covers_every_quarter_hour_below_it() {
    let rig = backlog("s1", 3, 4, 120).open();
    let cut = rig.cut();
    assert!(rig.root_k() < cut, "{:?} {:?}", rig.root_k(), cut);
    rig.w.settle_tree().unwrap();
    let (root, _) = tree_state(&rig.fs, &rig.dir);
    assert!(root.checkpoint >= cut, "S-1");
    let first = rig.current.values().flat_map(|c| c.keys()).min().unwrap();
    let q = kvik_tree::set::QUARTER;
    let last = rig.clock.wall().0 - rig.clock.wall().0.rem_euclid(q);
    assert!(kvik_tree::set::covered(
        &root,
        2,
        first - first.rem_euclid(q),
        last
    ));
    assert_eq!(rig.w.dirty.len(), 0);
    rig.assert_folded();
}

#[test]
fn settle_on_a_store_with_facts_and_no_root_backfills_every_quarter_hour() {
    let fs = MemFs::new();
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let dir = PathBuf::from("tree-settle/rootless");
    let w = super::tests::open_with(&fs, &clock, &dir, false);
    let ids = (0..3)
        .map(|i| {
            let spec = SeriesSpec::new(
                format!("s/x/{i}"),
                Kind::Gauge {
                    value: ValueType::F64,
                },
                "W",
            )
            .expected_interval(Duration::from_secs(5));
            w.define(&spec).unwrap()
        })
        .collect();
    let mut rig = Rig {
        fs,
        clock,
        dir,
        w,
        ids,
        current: BTreeMap::new(),
    };
    rig.bulk(3, 300);
    let rig = rig.into_base().open();
    rig.w.settle_tree().unwrap();
    let (root, _) = tree_state(&rig.fs, &rig.dir);
    let first = rig.current.values().flat_map(|c| c.keys()).min().unwrap();
    let q = kvik_tree::set::QUARTER;
    let last = rig.clock.wall().0 - rig.clock.wall().0.rem_euclid(q);
    assert!(kvik_tree::set::covered(
        &root,
        2,
        first - first.rem_euclid(q),
        last
    ));
    rig.assert_folded();
}

#[test]
fn settle_writes_the_parts_and_root_a_paced_job_writes_at_the_same_cut() {
    let base = backlog("s2", 3, 2, 300);
    let settled = files_after(&base, |r| {
        r.job().set_series_piece(24);
        r.w.settle_tree().unwrap();
    });
    let paced = files_after(&base, |r| {
        r.job().set_series_piece(24);
        r.paced_to_checkpoint();
    });
    assert_eq!(settled, paced, "S-2");
}

#[test]
fn settle_runs_past_the_cap_and_paced_steps_after_it_stay_within_the_cap() {
    let mut rig = backlog("s3", 3, 2, 300).open();
    let j = rig.job();
    j.set_series_piece(1);
    j.unit_cost(Some(Duration::from_millis(10)));
    rig.read_now();
    rig.w.settle_tree().unwrap();
    assert!(
        j.units_spent() > CAP_WORK,
        "settle ran {:?}",
        j.units_spent()
    );
    rig.bulk(2, 300);
    rig.read_now();
    let mut steps: Vec<(Duration, Duration)> = Vec::new();
    let mut now = later(2 * INTERVAL);
    for _ in 0..2_000 {
        let before = j.units_spent();
        j.step(rig.synced(), now, false);
        steps.push((now, j.units_spent() - before));
        now = later(Duration::from_millis(250));
    }
    assert!(
        steps.iter().any(|s| !s.1.is_zero()),
        "the paced job resumed"
    );
    for &(at, _) in &steps {
        let held: Duration = steps
            .iter()
            .filter(|s| s.0 >= at && s.0 < at + CAP_WINDOW)
            .map(|s| s.1)
            .sum();
        assert!(held <= CAP_WORK, "S-3: {held:?} in a window");
    }
}

#[test]
fn settle_on_a_tree_at_the_cut_returns_at_once_and_writes_nothing() {
    let rig = backlog("settled", 2, 1, 600).open();
    rig.w.settle_tree().unwrap();
    let files = rig.tree_files();
    rig.w.settle_tree().unwrap();
    assert_eq!(rig.tree_files(), files);
}

#[test]
fn writes_during_settle_above_its_cut_stay_marked_for_the_next() {
    let mut rig = backlog("writes-during", 2, 1, 600).open();
    rig.w.settle_tree().unwrap();
    rig.emit(Intent::Normal, &[(0, 30, Some(5.0)), (1, 20, Some(6.0))]);
    assert!(rig.w.dirty.len() > 0);
    rig.w.settle_tree().unwrap();
    assert_eq!(rig.w.dirty.len(), 0);
    rig.assert_folded();
}

#[test]
fn a_second_settle_while_one_runs_waits_for_it_and_both_reach_their_cuts() {
    let rig = backlog("join", 2, 2, 300).open();
    let gate = Gate::new(&rig.dir, Point::TreeReaders);
    let w = rig.w.clone();
    let first = std::thread::spawn(move || w.settle_tree());
    gate.reached();
    let w = rig.w.clone();
    let second = std::thread::spawn(move || w.settle_tree());
    std::thread::sleep(Duration::from_millis(50));
    assert!(!second.is_finished(), "the second call waits");
    gate.release();
    first.join().unwrap().unwrap();
    second.join().unwrap().unwrap();
    rig.assert_folded();
}

#[test]
fn paced_steps_stand_aside_while_a_settle_runs_and_work_again_after() {
    let rig = backlog("aside", 2, 1, 600).open();
    let j = rig.job();
    let gate = Gate::new(&rig.dir, Point::TreeReaders);
    let w = rig.w.clone();
    let settling = std::thread::spawn(move || w.settle_tree());
    gate.reached();
    let spent = j.units_spent();
    assert_eq!(
        j.step(rig.synced(), later(2 * INTERVAL), false),
        Some(super::job::PACED_WAIT)
    );
    assert_eq!(j.units_spent(), spent, "no paced work during a settle");
    gate.release();
    settling.join().unwrap().unwrap();
    assert_ne!(
        j.step(rig.synced(), later(2 * INTERVAL), false),
        Some(super::job::PACED_WAIT)
    );
}

#[test]
fn a_settle_joined_while_it_fails_returns_its_failure_to_both_and_the_paced_job_recovers() {
    let rig = backlog("join-fail", 2, 2, 300).open();
    let gate = Gate::new(&rig.dir, Point::TreeReaders);
    let w = rig.w.clone();
    let first = std::thread::spawn(move || w.settle_tree());
    gate.reached();
    let w = rig.w.clone();
    let second = std::thread::spawn(move || w.settle_tree());
    std::thread::sleep(Duration::from_millis(50));
    for op in [kvik_log::fs::FaultOp::Create, kvik_log::fs::FaultOp::Write] {
        for _ in 0..64 {
            rig.fs.fail_nth(op, "/tree/", 0, std::io::ErrorKind::Other);
        }
    }
    gate.release();
    let (a, b) = (first.join().unwrap(), second.join().unwrap());
    assert!(matches!(a, Err(crate::SettleError::Failed { .. })), "{a:?}");
    assert_eq!(format!("{a:?}"), format!("{b:?}"));
    assert!(rig.job().behind().is_some(), "reported as tree_behind");
    rig.fs.restart();
    rig.paced_to_rest();
    rig.paced_to_rest();
    rig.assert_folded();
    assert_eq!(rig.job().behind(), None);
}

#[test]
fn a_shutdown_during_settle_ends_it_with_closed_and_the_next_start_catches_up() {
    let mut rig = backlog("shutdown", 2, 2, 300).open();
    let gate = Gate::new(&rig.dir, Point::TreeReaders);
    let w = rig.w.clone();
    let settling = std::thread::spawn(move || w.settle_tree());
    gate.reached();
    let w = rig.w.clone();
    let stop = std::thread::spawn(move || w.shutdown());
    while !rig.w.closed.load(std::sync::atomic::Ordering::SeqCst) {
        std::thread::yield_now();
    }
    gate.release();
    assert!(matches!(
        settling.join().unwrap(),
        Err(crate::SettleError::Closed)
    ));
    stop.join().unwrap().unwrap();
    assert!(matches!(
        rig.w.settle_tree(),
        Err(crate::SettleError::Closed)
    ));
    rig.w = open_one_unit(&rig.fs, &rig.clock, &rig.dir);
    rig.w.settle_tree().unwrap();
    rig.assert_folded();
}

#[test]
fn a_dropped_reader_slot_ends_a_settle_with_closed() {
    let rig = backlog("dropped", 1, 1, 600).open();
    let closed = || true;
    assert_eq!(rig.job().settle(&closed), Err(Unsettled::Closed));
}

#[test]
fn a_crash_at_any_operation_of_a_settle_reopens_to_the_tree_the_paced_job_reaches() {
    let base = backlog("crash", 2, 1, 600);
    let ops = {
        let probe = base.open();
        probe.job().set_series_piece(1);
        probe.fs.clear_ops();
        probe.w.settle_tree().unwrap();
        probe.fs.ops().len()
    };
    assert!(ops > 4, "{ops} operations");
    let mut reached = BTreeMap::new();
    for n in 0..ops {
        let mut rig = base.open();
        rig.job().set_series_piece(1);
        rig.fs.crash_after(n);
        let out = rig.w.settle_tree();
        assert!(
            out.is_ok() || matches!(out, Err(crate::SettleError::Failed { .. })),
            "{out:?}"
        );
        rig.kill();
        rig.paced_to_rest();
        rig.paced_to_rest();
        rig.assert_folded();
        let temporaries = rig
            .tree_files()
            .keys()
            .filter(|k| k.ends_with(".tmp"))
            .count();
        assert_eq!(temporaries, 0, "crash after {n}");
        reached.insert(n, out.is_ok());
    }
    assert!(reached.values().any(|&ok| !ok), "some crash hit the settle");
}

fn settle_cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(8, |n: u32| (n / 16).clamp(8, 64))
}

#[test]
fn one_pass_and_series_by_series_agree_with_a_retired_series() {
    let mut rig = Rig::new("retired", 3);
    rig.bulk(2, 300);
    let rig = rig.into_base().open();
    let t = Timestamp(rig.clock.wall().0 - (DAY_S as i64) * 1_000_000_000);
    crate::durable::read::chunk_rig::moving(&rig.clock, || rig.w.retire(rig.ids[1], t).unwrap());
    let base = rig.into_base();
    let files = |per: bool| {
        let r = base.open();
        r.job().set_series_piece(5);
        r.job().set_per_series(per);
        r.w.settle_tree().unwrap();
        r.tree_files()
    };
    let (one, per) = (files(false), files(true));
    assert!(!one.is_empty());
    assert_eq!(one, per);
}

#[test]
fn one_pass_and_series_by_series_checkpoints_of_generated_histories_write_the_same_bytes() {
    use proptest::test_runner::TestRunner;
    let mut runner = TestRunner::new(ProptestConfig {
        cases: settle_cases(),
        ..ProptestConfig::default()
    });
    let input = (
        1usize..5,
        prop::collection::vec(
            (
                0usize..4,
                1u64..3 * DAY_S,
                prop::option::weighted(0.9, -50.0..50.0f64),
            ),
            1..200,
        ),
        prop::sample::select(vec![1usize, 3, 24, usize::MAX]),
        any::<bool>(),
        prop::option::of(0usize..4),
    );
    runner
        .run(&input, |(n, readings, piece, settle, retire)| {
            let mut rig = Rig::new("generated", n);
            let readings: Vec<_> = readings
                .into_iter()
                .map(|(i, a, v)| (i % n, a, v))
                .collect();
            rig.emit(Intent::Normal, &readings);
            let mut base = rig.into_base();
            if let Some(k) = retire {
                let rig = base.open();
                let t = Timestamp(rig.clock.wall().0 - DAY_S as i64 * 1_000_000_000);
                crate::durable::read::chunk_rig::moving(&rig.clock, || {
                    rig.w.retire(rig.ids[k % n], t).unwrap()
                });
                base = rig.into_base();
            }
            let run = |per: bool| {
                move |r: &Rig| {
                    r.job().set_series_piece(piece);
                    r.job().set_per_series(per);
                    if settle {
                        r.w.settle_tree().unwrap();
                    } else {
                        r.paced_to_rest();
                    }
                }
            };
            let one = files_after(&base, run(false));
            let per = files_after(&base, run(true));
            prop_assert_eq!(one, per);
            Ok(())
        })
        .unwrap();
}
