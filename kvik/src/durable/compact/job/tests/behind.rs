//! Health says `CompactionBehind` only while a listed segment waits (Q-13789).

use super::merges::{job_on, side_job, three_runs};
use super::*;

const HOURS: Duration = Duration::from_secs(10 * 3_600);

fn seal_listed(r: &Rig, w: &Arc<Writer>, series: SeriesId, t: i64) {
    let before = r.listed(&w.store_id);
    r.seal(w, series, t);
    r.until("listed", || r.listed(&w.store_id) > before);
}

/// The lag's cause as health gives it ten hours from now.
fn behind(r: &Rig, job: &Compactor) -> Option<CompactionCause> {
    let later = r.clock.wall().0 + i64::try_from(HOURS.as_nanos()).unwrap();
    lock(&job.report()).behind(later).map(|(_, cause)| cause)
}

fn step_until(job: &mut Compactor, what: &str, f: impl Fn(&Compactor) -> bool) {
    for _ in 0..10_000 {
        if f(job) {
            return;
        }
        if job.next() == Next::Idle {
            // The store's own lister held the manifest slot at the plan or the publish.
            job.replan();
            job.publish_at = None;
            std::thread::sleep(Duration::from_millis(1));
        } else {
            job.step();
        }
    }
    panic!("never came: {what}");
}

fn settle(job: &mut Compactor, target: &mut Target) {
    for _ in 0..10_000 {
        match job.settle_step(target) {
            SettleStep::Reached => return,
            SettleStep::More => {}
            // The store's own lister holds the manifest slot.
            SettleStep::Idle => std::thread::sleep(Duration::from_millis(1)),
            SettleStep::Failed(e) => panic!("{e}"),
        }
    }
    panic!("the settle does not end");
}

/// Steps through a run of a waiting segment, with the lag it leaves seen on the way.
fn runs(r: &Rig, job: &mut Compactor) {
    step_until(job, "a run", |j| {
        matches!(j.state, State::Run(_, Work::Run))
    });
    assert_eq!(
        behind(r, job),
        Some(CompactionCause::Share),
        "a segment waits"
    );
}

#[test]
fn health_does_not_say_behind_while_a_merge_runs_and_no_segment_waits() {
    let r = three_runs("behind-merge");
    let w = r.open(Job::ListOnly);
    let series = define(&w);
    seal_listed(&r, &w, series, 6);
    let (r, w, mut job) = job_on(r, w);
    r.clock.advance(HOURS);
    runs(&r, &mut job);
    step_until(&mut job, "a merge", |j| {
        matches!(j.state, State::Run(_, Work::Merge(..)))
    });
    assert_eq!(behind(&r, &job), None);
    w.shutdown().unwrap();
}

#[test]
fn health_does_not_say_behind_during_a_retirement_read_back_with_no_segment_waiting() {
    let (r, w, mut job) = side_job("behind-read-back");
    let series = define(&w);
    // A segment before each plan, so that the plan that begins the read-back follows a run.
    for t in 0.. {
        assert!(t < 60, "no read-back in ten hours");
        r.clock.advance(Duration::from_secs(600));
        seal_listed(&r, &w, series, 10 + t);
        job.replan();
        runs(&r, &mut job);
        for _ in 0..1_000 {
            if matches!(job.state, State::ReadBack(..)) || job.next() == Next::Idle {
                break;
            }
            job.step();
        }
        if matches!(job.state, State::ReadBack(..)) {
            break;
        }
    }
    assert_eq!(behind(&r, &job), None);
    w.shutdown().unwrap();
}

#[test]
fn health_does_not_say_behind_while_a_repair_runs_and_no_segment_waits() {
    let r = listed_store("behind-repair");
    let w = r.open(Job::On);
    let id = w.store_id;
    r.until("caught up", || r.caught_up(&id));
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    let series = define(&w);
    seal_listed(&r, &w, series, 6);
    let (r, w, mut job) = job_on(r, w);
    let c = r.catalogue(&id);
    let file = c.live().find(|e| e.description.kind == kind::COMPACTED);
    let d = &file.unwrap().description;
    job.latch
        .mark_damaged((d.generation, d.file_id), "a block failed".into());
    runs(&r, &mut job);
    step_until(&mut job, "a repair", |j| {
        matches!(j.state, State::Run(_, Work::Repair(_)))
    });
    assert_eq!(behind(&r, &job), None);
    w.shutdown().unwrap();
}

#[test]
fn a_settle_that_reached_its_target_leaves_no_lag_in_health() {
    let r = listed_store("behind-settle");
    let w = r.open(Job::ListOnly);
    let (r, w, mut job) = job_on(r, w);
    job.settle_begin();
    let mut target = Target::new(job.sealed_now().unwrap());
    step_until(&mut job, "a run", |j| matches!(j.state, State::Run(..)));
    assert_eq!(behind(&r, &job), Some(CompactionCause::Share));
    settle(&mut job, &mut target);
    assert_eq!(lock(&job.report()).waiting_since, None);
    assert_eq!(behind(&r, &job), None);
    w.shutdown().unwrap();
}

#[test]
fn a_segment_sealed_after_the_settle_began_still_counts_as_waiting() {
    let r = listed_store("behind-newer");
    let w = r.open(Job::ListOnly);
    let series = define(&w);
    let (r, w, mut job) = job_on(r, w);
    job.settle_begin();
    let mut target = Target::new(job.sealed_now().unwrap());
    step_until(&mut job, "a run", |j| matches!(j.state, State::Run(..)));
    let old = lock(&job.report()).waiting_since.unwrap();
    r.clock.advance(Duration::from_secs(600));
    let sealed_at = r.clock.wall().0;
    seal_listed(&r, &w, series, 6);
    settle(&mut job, &mut target);
    let since = lock(&job.report()).waiting_since;
    assert!(old < sealed_at && since == Some(sealed_at), "{since:?}");
    assert_eq!(behind(&r, &job), Some(CompactionCause::Share));
    w.shutdown().unwrap();
}

#[test]
fn a_settle_counts_the_lag_of_a_newer_segment_from_this_start_at_the_earliest() {
    let r = listed_store("behind-started");
    let w = r.open(Job::ListOnly);
    let series = define(&w);
    let (r, w, mut job) = job_on(r, w);
    job.settle_begin();
    let mut target = Target::new(job.sealed_now().unwrap());
    step_until(&mut job, "a run", |j| matches!(j.state, State::Run(..)));
    seal_listed(&r, &w, series, 6);
    let started = r.clock.wall().0 + 1;
    job.settings.started = started;
    settle(&mut job, &mut target);
    assert_eq!(lock(&job.report()).waiting_since, Some(started));
    w.shutdown().unwrap();
}

#[test]
fn a_settle_with_the_planner_stalled_at_a_newer_segment_leaves_the_lag() {
    let r = listed_store("behind-stalled-newer");
    let w = r.open(Job::ListOnly);
    let series = define(&w);
    let (r, w, mut job) = job_on(r, w);
    job.settle_begin();
    let target = job.sealed_now().unwrap();
    step_until(&mut job, "a run", |j| matches!(j.state, State::Run(..)));
    let since = lock(&job.report()).waiting_since;
    let old = r.segments();
    seal_listed(&r, &w, series, 6);
    let newer = r
        .segments()
        .into_keys()
        .find(|n| !old.contains_key(n) && SegmentName::parse(n).is_some_and(|n| n.sealed));
    let path = r.dir.join(LOG_DIR).join(newer.unwrap());
    let len = r.fs.read(&path).unwrap().len();
    r.fs.poke(&path, len - 40, &[0; 40]);
    settle(&mut job, &mut Target::new(target));
    assert!(since.is_some());
    assert_eq!(lock(&job.report()).waiting_since, since);
    assert_eq!(behind(&r, &job), Some(CompactionCause::Share));
    w.shutdown().unwrap();
}

#[test]
fn a_stalled_or_panicked_job_still_says_behind() {
    let r = listed_store("behind-stalled");
    let first = r.segments().into_keys().next().unwrap();
    let file_id = SegmentName::parse(&first).unwrap().file_id;
    let path = r.dir.join(LOG_DIR).join(first);
    let len = r.fs.read(&path).unwrap().len();
    r.fs.poke(&path, len - 40, &[0; 40]);
    let w = r.open(Job::ListOnly);
    let (r, w, mut job) = job_on(r, w);
    step_until(&mut job, "a stall", |j| {
        matches!(lock(&j.report()).halt, Some(Halt::Stalled(_)))
    });
    assert_eq!(behind(&r, &job), Some(CompactionCause::Stalled { file_id }));
    w.shutdown().unwrap();

    let r = listed_store("behind-panicked");
    let w = r.open(Job::ListOnly);
    let (r, w, mut job) = job_on(r, w);
    let mut target = Target::new(job.sealed_now().unwrap());
    settle(&mut job, &mut target);
    assert_eq!(behind(&r, &job), None);
    guarded(&mut job, (), |_| panic!("injected"));
    assert_eq!(
        behind(&r, &job),
        Some(CompactionCause::Stopped),
        "with nothing waiting"
    );
    w.shutdown().unwrap();
}
