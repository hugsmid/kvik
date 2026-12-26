//! A merge as a task of the job: stepped, published once, held while it runs, and waiting for room (Q-4250, Q-12868).

use kvik_chunk::file::Level;

use super::super::super::running::Work;
use super::upper::{
    drive_until, live_at, lower_in_week, split_ranges, week_due, week_due_with, week_ranges,
};
use super::*;

/// Drives the job until it has begun a merge, and takes `steps` steps of it.
fn mid_merge(r: &Rig, job: &mut Compactor, steps: usize) {
    r.until("a merge begun", || {
        r.clock.advance(Duration::from_secs(1));
        while job.next() != Next::Idle {
            if matches!(job.state, State::Run(_, Work::Merge(..))) {
                return true;
            }
            job.step();
        }
        false
    });
    for _ in 0..steps {
        assert_ne!(job.next(), Next::Idle);
        job.step();
        assert!(matches!(job.state, State::Run(_, Work::Merge(..))));
    }
}

fn temporaries(r: &Rig) -> usize {
    r.data().iter().filter(|n| n.ends_with(".tmp")).count()
}

#[test]
fn a_merge_runs_in_steps_and_publishes_once() {
    let (r, w, mut job) = week_due("stepped-merge", true);
    let id = w.store_id;
    mid_merge(&r, &mut job, 0);
    let before = r.catalogue(&id).last_epoch();
    let merges = lock(&job.report()).merges;
    let mut steps = 0;
    while matches!(job.state, State::Run(..)) {
        assert_ne!(job.next(), Next::Idle);
        r.clock.advance(Duration::from_millis(1));
        job.step();
        steps += 1;
        let now = r.catalogue(&id).last_epoch();
        assert_eq!(now, before, "nothing is published in mid merge");
    }
    assert!(steps > 20, "{steps} steps");
    assert!(matches!(job.state, State::Publish(..)));
    job.step();
    assert_eq!(live_at(&r, &id, Level::Week), 1);
    drive(&r, &mut job, 30);
    let report = job.report();
    assert_eq!(lock(&report).merges, merges + 1);
    assert!(lock(&report).longest_merge >= Duration::from_millis(steps));
    w.shutdown().unwrap();
    sound(&r, &id);
}

#[test]
fn a_file_a_merge_reads_is_held_until_its_publish() {
    let (r, w, mut job) = week_due("stepped-holds", true);
    let id = w.store_id;
    mid_merge(&r, &mut job, 3);
    let inputs = match &job.state {
        State::Run(_, Work::Merge(retired, _)) => retired.clone(),
        _ => unreachable!("in a merge"),
    };
    let c = r.catalogue(&id);
    assert!(inputs.len() > 1);
    assert!(inputs.iter().all(|f| job.holds(&c, f.file_ref())));
    w.shutdown().unwrap();
}

/// A critical mark above the rig's free space: no output has room, whatever the writer frees meanwhile.
const NO_ROOM: u64 = 1 << 50;

#[test]
fn a_merge_waits_while_there_is_no_room_for_its_output() {
    let (r, w, mut job) = week_due("stepped-room", true);
    let id = w.store_id;
    mid_merge(&r, &mut job, 0);
    // The runs are made; the merge is planned again, with no room.
    job.state = State::Plan;
    job.settings.disk_critical = NO_ROOM;
    drive(&r, &mut job, 90);
    let report = job.report();
    assert_eq!(lock(&report).halt, Some(Halt::OutOfSpace));
    assert_eq!(live_at(&r, &id, Level::Week), 0);
    assert_eq!(temporaries(&r), 0);
    assert!(lock(&report).removed > 0, "files retired earlier still go");
    job.settings.disk_critical = 0;
    drive(&r, &mut job, 5);
    assert_eq!(live_at(&r, &id, Level::Week), 1);
    assert_eq!(lock(&report).halt, None);
    w.shutdown().unwrap();
    sound(&r, &id);
}

#[test]
fn a_run_with_no_room_does_not_hold_up_the_removal_that_frees_it() {
    let (r, w, mut job) = week_due("stepped-run-room", true);
    let id = w.store_id;
    job.settings.disk_critical = NO_ROOM;
    drive(&r, &mut job, 90);
    let report = job.report();
    assert_eq!(lock(&report).halt, Some(Halt::OutOfSpace));
    assert_eq!(lock(&report).runs, 0);
    assert!(lock(&report).removed > 0);
    job.settings.disk_critical = 0;
    drive(&r, &mut job, 5);
    assert_eq!(lock(&report).runs, 1);
    w.shutdown().unwrap();
    sound(&r, &id);
}

#[test]
fn a_shutdown_in_mid_merge_leaves_the_inputs_live_and_only_temporary_files_which_the_next_start_removes()
 {
    let (r, w, mut job) = week_due_with("stepped-shutdown", "a/c/other");
    job.settings.size_cap = 1;
    let id = w.store_id;
    mid_merge(&r, &mut job, 0);
    let named = r.data();
    let before = lower_in_week(&r, &id);
    while temporaries(&r) == 0 {
        assert!(matches!(job.state, State::Run(..)), "an output begun");
        job.step();
    }
    assert!(matches!(job.state, State::Run(..)));
    drop(job);
    w.shutdown().unwrap();
    assert_eq!(lower_in_week(&r, &id), before, "the inputs are live");
    let left: Vec<String> = r
        .data()
        .into_iter()
        .filter(|n| !named.contains(n))
        .collect();
    assert!(!left.is_empty(), "outputs were begun");
    assert!(left.iter().all(|n| n.ends_with(".tmp")), "{left:?}");
    let w = r.open(Job::ListOnly);
    assert_eq!(temporaries(&r), 0);
    let (r, w, mut job) = job_on(r, w);
    job.settings.upper = true;
    job.settings.size_cap = 1;
    drive_until(&r, &mut job, "the week split", |r| {
        week_ranges(r, &id) == split_ranges()
    });
    w.shutdown().unwrap();
    sound(&r, &id);
}
