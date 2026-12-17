//! Levels 3 and 4 as the running job writes them (design 7.1b sections 2 and 5): the day merge, the checkpoint of
//! late readings into a merged day, a restart and a second merge, each charted bit for bit as the fact path charts.

use std::io::Write;

use kvik_tree::set::{Key, Seen};

use super::*;
use crate::durable::tree::job::INTERVAL;
use crate::durable::tree::tests::{later, skew, tree_state};

const DAY: i64 = 24 * HOUR;

/// A run to rest takes two steps at the head, so a job needing many more has stopped making progress.
const STEP_LIMIT: usize = 16;
/// The longest a single step may run: the head's slowest takes under 2 s. Without roll-up cover the merge never ends inside one step, so a step bound
/// alone would not fail the test.
const STEP_DEADLINE: Duration = Duration::from_secs(STEP_SECS);
const STEP_SECS: u64 = 30;

/// The first readings' end: the rig's start.
const START: &str = "2026-01-05T12:00:00Z";
/// The whole UTC day the tests write late readings into, merged by then: 2026-01-04.
const D: i64 = 1_767_484_800 * S;

fn rolled_steps() -> Vec<Resolution> {
    let mut v: Vec<Resolution> = [2u64, 4, 6, 24, 48]
        .iter()
        .map(|h| Resolution::Step(Duration::from_secs(h * 3_600)))
        .collect();
    v.push(Resolution::Auto { max_points: 24 });
    v.push(Resolution::Auto { max_points: 23 });
    v
}

fn rolled_ranges() -> Vec<(i64, i64)> {
    vec![
        (D - DAY, D + DAY),
        (D + 2 * HOUR, D + 10 * HOUR),
        (D - DAY + 7 * MIN, D + DAY - 3 * S),
        (D - DAY, D + 2 * DAY),
    ]
}

fn reader_of(rig: &Rig) -> Arc<DurableReader> {
    let mut env = crate::env::Env::test(rig.clock.clone());
    env.fs = Arc::new(rig.fs.clone());
    env.background_timers = false;
    let hour = Duration::from_secs(3_600);
    Arc::new(DurableReader::open(&rig.dir, &env, hour, hour).unwrap())
}

/// One job step, failing the test if it does not return within [`STEP_DEADLINE`].
fn step_within(job: &Arc<crate::durable::tree::Job>, synced: kvik_log::writer::Position, now: Duration) {
    let (done, rx) = std::sync::mpsc::channel();
    let job = job.clone();
    std::thread::spawn(move || {
        job.step(synced, now, false);
        let _ = done.send(());
    });
    if rx.recv_timeout(STEP_DEADLINE).is_err() {
        // Unwinding would drop the rig, whose shutdown waits on the step's lock.
        let _ = writeln!(
            std::io::stderr(),
            "a job step did not return within {STEP_SECS} s"
        );
        std::process::exit(101);
    }
}

impl Rig {
    /// Moves the wall clock, and the log's, on by `d`.
    fn advance_all(&self, d: i64) {
        self.advance(d);
        skew().fetch_add(d as u64, std::sync::atomic::Ordering::SeqCst);
    }

    /// Steps the hand-stepped job from a due checkpoint until nothing is in hand; false if the files crashed first.
    fn to_rest(&self) -> bool {
        let job = self.w.tree.clone().unwrap();
        let mut now = later(2 * INTERVAL);
        for i in 0..STEP_LIMIT {
            let Ok(synced) = self.w.log().as_ref().unwrap().sync_mark() else {
                return false;
            };
            step_within(&job, synced, now);
            if self.fs.crashed() {
                return false;
            }
            if i > 0 && job.in_hand().is_none() {
                return true;
            }
            now = later(Duration::from_secs(1));
        }
        panic!("the job never came to rest");
    }

    /// Emits `(absolute time, code)` readings.
    fn emit_at(&self, intent: Intent, readings: &[(i64, u8)]) {
        let now = self.now();
        let rs: Vec<(i64, u8)> = readings.iter().map(|&(t, c)| (now - t, c)).collect();
        self.emit(intent, &rs);
    }
}

/// A rig whose readings span 2026-01-03 to the start, with late readings, revisions and restarts, checkpointed,
/// and its clock moved past the late window of every day it wrote.
fn written(name: &str, every: Duration) -> Rig {
    let mut rig = Rig::new_at(name, true, every, START);
    let first: Vec<(i64, u8)> = (0..3_000i64)
        .map(|k| (k * 71 * S, (k % 251) as u8))
        .collect();
    history(
        &mut rig,
        &first,
        &[(5 * HOUR, 1), (31 * HOUR + 3 * S, 2)],
        true,
    );
    rig.checkpoint();
    rig.advance_all(2 * DAY + HOUR);
    rig
}

/// The visible entries of levels 3 and 4 over day `D` and the day before, per `(series, level, start)`.
fn rolled(rig: &Rig) -> BTreeMap<Key, Seen> {
    let (_, vis) = tree_state(&rig.fs, &rig.dir);
    vis.into_iter()
        .filter(|((_, l, s), _)| *l >= 3 && (D - DAY..D + DAY).contains(s))
        .collect()
}

/// Charts through the tree equal the fact path at roll-up steps; the levels are covered over `D`; a day step over
/// the two days takes exactly one day node per series and day. Returns the roll-up entries.
fn assert_rolled(rig: &Rig) -> BTreeMap<Key, Seen> {
    let root = rig.newest_root();
    for level in [3, 4] {
        assert!(
            kvik_tree::set::covered(&root, level, D - DAY, D + DAY),
            "level {level} covered"
        );
    }
    let vis = rolled(rig);
    let days = vis.keys().filter(|k| k.1 == 4).count() as u64;
    let twos = vis.keys().filter(|k| k.1 == 3).count() as u64;
    assert!(days >= 2 * 5, "{days} day entries");
    assert!(twos >= 12 * days / 2, "{twos} two-hour entries");
    let r = reader_of(rig);
    assert!(assert_t7_at(&r, rig, &rolled_ranges(), &rolled_steps()) > 0);
    let day = [Resolution::Step(Duration::from_secs(86_400))];
    assert_eq!(assert_t7_at(&r, rig, &[(D - DAY, D + DAY)], &day), days);
    let two = [Resolution::Step(Duration::from_secs(7_200))];
    assert_eq!(assert_t7_at(&r, rig, &[(D, D + DAY)], &two), twos / 2);
    vis
}

/// Late readings and a revision inside `D`'s 2-hour span at 04:00, read through the stretch and then checkpointed.
fn late_into_d(rig: &Rig, code: u8) {
    rig.emit_at(
        Intent::Normal,
        &[
            (D + 5 * HOUR + 7 * S + i64::from(code), code),
            (D + 4 * HOUR + 59 * MIN, 233),
        ],
    );
    rig.emit_at(Intent::Revise, &[(D + 4 * HOUR + 30 * MIN, code ^ 0x55)]);
    assert_t7_at(&reader_of(rig), rig, &rolled_ranges(), &rolled_steps());
}

#[test]
fn roll_ups_the_job_writes_chart_as_the_facts_through_late_data_a_restart_and_a_second_merge() {
    for every in [QUARTERS_ONLY, WITH_MINUTES] {
        roll_ups_through_late_data_a_restart_and_a_second_merge_at(every);
    }
}

fn roll_ups_through_late_data_a_restart_and_a_second_merge_at(every: Duration) {
    let mut rig = written("job-levels", every);
    assert!(rolled(&rig).is_empty(), "no roll-up before the day merge");
    assert!(rig.to_rest());
    let merged = assert_rolled(&rig);

    late_into_d(&rig, 17);
    assert!(rig.to_rest());
    let late = assert_rolled(&rig);
    let moved: Vec<(u8, i64)> = late
        .iter()
        .filter(|(k, s)| merged.get(*k).map(|m| m.as_of) != Some(s.as_of))
        .map(|((_, l, s), _)| (*l, *s))
        .collect();
    assert!(!moved.is_empty());
    for (l, s) in &moved {
        assert!(
            (*l == 3 && *s == D + 4 * HOUR) || (*l == 4 && *s == D),
            "only the late span's ancestors move: level {l} at {s}"
        );
    }
    assert_eq!(late.len(), merged.len());

    rig.checkpoint();
    assert!(rig.to_rest());
    assert_eq!(assert_rolled(&rig), late, "a restart keeps the roll-ups");

    let over_d = |rig: &Rig| -> Vec<u64> {
        rig.newest_root()
            .parts
            .iter()
            .filter(|p| p.period_start <= D && D < p.period_start + p.period_len as i64)
            .map(|p| p.seq)
            .collect()
    };
    let first = over_d(&rig);
    for code in 20..32 {
        late_into_d(&rig, code);
        rig.advance_all(INTERVAL.as_nanos() as i64);
        assert!(rig.to_rest());
    }
    rig.advance_all(DAY);
    assert!(rig.to_rest());
    let now = over_d(&rig);
    assert!(
        now.len() <= 5 && first.iter().all(|s| !now.contains(s)),
        "the day is merged again: {first:?} then {now:?}"
    );
    assert_rolled(&rig);
}

/// A copy of `base`'s files as a kill leaves them, opened by a new hand-stepped writer.
fn opened(base: &Rig, fs: MemFs) -> Rig {
    fs.restart();
    let w = open_hand(&fs, &base.clock, &base.dir);
    Rig {
        fs,
        clock: base.clock.clone(),
        dir: base.dir.clone(),
        w,
        ids: base.ids.clone(),
        hand: true,
        model: None,
    }
}

fn temporaries(rig: &Rig) -> usize {
    rig.fs.read_dir(&rig.dir.join(DIR)).map_or(0, |es| {
        es.iter().filter(|e| e.name.ends_with(".tmp")).count()
    })
}

/// Crashes at each operation of the job's run to rest from `base`, then loses power: the reopened store charts as
/// the facts do, and the job then rests with the roll-ups written. Returns the runs the crash cut short.
fn crash_at_each_operation(base: &Rig) -> usize {
    let ops = {
        let probe = opened(base, base.fs.snapshot());
        probe.fs.clear_ops();
        assert!(probe.to_rest());
        probe.fs.ops().len()
    };
    assert!(ops > 4, "{ops} operations");
    let mut cut = 0;
    for n in 0..ops {
        let rig = opened(base, base.fs.snapshot());
        rig.fs.crash_after(n);
        if !rig.to_rest() {
            cut += 1;
        }
        let _ = rig.w.shutdown();
        rig.fs.power_loss();
        let rig = opened(base, rig.fs.snapshot());
        assert_t7_at(&reader_of(&rig), &rig, &rolled_ranges(), &rolled_steps());
        assert!(rig.to_rest(), "crash after {n}");
        assert_eq!(temporaries(&rig), 0, "crash after {n}");
        assert_rolled(&rig);
    }
    cut
}

#[test]
fn a_crash_at_any_operation_of_the_day_merge_reopens_to_reads_equal_to_the_facts_and_roll_ups() {
    let base = written("crash-merge", QUARTERS_ONLY);
    assert!(crash_at_each_operation(&base) > 0);
}

#[test]
fn a_crash_at_any_operation_of_a_late_checkpoint_into_a_merged_day_reopens_to_reads_equal_to_the_facts()
 {
    let base = written("crash-late", QUARTERS_ONLY);
    assert!(base.to_rest());
    late_into_d(&base, 41);
    assert!(crash_at_each_operation(&base) > 0);
}
