use kvik_chunk::file::Level;

use super::*;
use crate::durable::manifest::listing::LISTS;

/// The rig's facts sit in the epoch's first week, long ended.
const WEEK: i64 = 7 * 86_400_000_000_000;

pub(super) fn live_at(r: &Rig, id: &[u8; 16], level: Level) -> usize {
    let c = r.catalogue(id);
    c.live()
        .filter(|e| e.description.class == kvik_files::desc::FileClass::Current)
        .filter(|e| {
            c.layout(e.description.file_ref())
                .is_some_and(|l| l.level == level as u8)
        })
        .count()
}

/// A store whose old week holds an hour file and a newer L0 file, with a side job; `upper` switches the week level.
pub(super) fn week_due(name: &str, upper: bool) -> (Rig, Arc<Writer>, Compactor) {
    let r = week_base(name);
    let w = r.open(Job::ListOnly);
    let (r, w, mut job) = job_on(r, w);
    job.settings.upper = upper;
    (r, w, job)
}

/// The store of `week_due`, closed.
fn week_base(name: &str) -> Rig {
    week_base_with(name, "a/b/note")
}

/// The store of `week_due`, closed, its last segment's fact in the series `last`.
fn week_base_with(name: &str, last: &str) -> Rig {
    week_base_sealed(name, last, false)
}

/// With `apart`, the definition of `last` is in a segment of its own, as the seal timer leaves it where the thread
/// stands between the definition and the fact.
fn week_base_sealed(name: &str, last: &str, apart: bool) -> Rig {
    let (r, w, job) = side_job(name);
    w.shutdown().unwrap();
    drop(job);
    let w = r.open(Job::ListOnly);
    let durable = || w.log().as_ref().unwrap().stats().durable;
    let series = w
        .define(&crate::SeriesSpec::new(last, crate::Kind::Text, ""))
        .unwrap();
    if apart {
        let p = durable();
        r.until("the definition sealed", || r.sealed_through(p));
    }
    r.seal(&w, series, 6);
    let p = durable();
    r.until("the fact listed", || {
        r.listed_end(&w.store_id).get(&p.generation) >= Some(&p.sequence)
    });
    w.shutdown().unwrap();
    r
}

/// The stepped job does not hear of a listing, so one that plans before the last fact is listed never splits the week.
/// Here nothing is listed beside the job: the store of `week_due` is to have listed it.
#[test]
fn a_week_is_split_whole_where_its_last_series_is_defined_in_a_segment_of_its_own() {
    let r = week_base_sealed("week-split-apart", "a/c/other", true);
    LISTS.set(false);
    let w = r.open(Job::ListOnly);
    LISTS.set(true);
    let (r, w, mut job) = job_on(r, w);
    job.settings.upper = true;
    job.settings.size_cap = 1;
    let id = w.store_id;
    drive_until(&r, &mut job, "the week split", |r| {
        week_ranges(r, &id) == split_ranges()
    });
    assert_eq!(lower_in_week(&r, &id), 0);
    w.shutdown().unwrap();
    sound(&r, &id);
}

#[test]
fn with_the_upper_levels_on_the_job_merges_an_ended_weeks_files_into_one_week_file() {
    let (r, w, mut job) = week_due("week-merge", true);
    let id = w.store_id;
    drive_until(&r, &mut job, "the week merged", |r| {
        live_at(r, &id, Level::Week) > 0
    });
    assert_eq!(live_at(&r, &id, Level::Week), 1, "one week file");
    let c = r.catalogue(&id);
    let live: Vec<_> = c
        .live()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .filter(|e| {
            c.layout(e.description.file_ref())
                .is_some_and(|l| l.level < Level::Week as u8 && l.period_start < WEEK)
        })
        .collect();
    assert!(live.is_empty(), "no lower file is left in the week");
    assert_eq!(lower_in_week(&r, &id), 0);
    w.shutdown().unwrap();
    sound(&r, &id);
}

#[test]
fn with_the_upper_levels_off_the_week_waits() {
    let (r, w, mut job) = week_due("week-off", false);
    let id = w.store_id;
    drive(&r, &mut job, 30);
    assert_eq!(live_at(&r, &id, Level::Week), 0);
    w.shutdown().unwrap();
}

#[test]
fn a_kill_at_any_file_operation_of_a_week_merge_leaves_a_store_that_merges_the_week_after_restart()
{
    fault_loop(week_base("week-faults"), None, &[]);
}

#[test]
fn with_the_upper_levels_on_a_week_output_above_the_size_cap_is_split_on_name_ranges() {
    let (r, w, mut job) = week_due_with("week-split", "a/c/other");
    job.settings.size_cap = 1;
    let id = w.store_id;
    drive_until(&r, &mut job, "the week split", |r| {
        week_ranges(r, &id) == split_ranges()
    });
    w.shutdown().unwrap();
    assert_eq!(week_ranges(&r, &id), split_ranges());
    assert_eq!(lower_in_week(&r, &id), 0);
    sound(&r, &id);
}

#[test]
fn with_the_upper_levels_off_the_size_cap_splits_nothing() {
    let (r, w, mut job) = week_due_with("week-nosplit", "a/c/other");
    job.settings.upper = false;
    job.settings.size_cap = 1;
    let id = w.store_id;
    drive(&r, &mut job, 30);
    w.shutdown().unwrap();
    let c = r.catalogue(&id);
    assert!(
        c.live()
            .filter_map(|e| c.layout(e.description.file_ref()))
            .all(|l| l.name_range.is_none())
    );
}

#[test]
fn a_kill_at_any_file_operation_of_a_split_week_merge_leaves_a_store_that_splits_the_week_after_restart()
 {
    fault_loop(
        week_base_with("week-split-faults", "a/c/other"),
        Some(1),
        &[],
    );
}

pub(super) fn week_due_with(name: &str, last: &str) -> (Rig, Arc<Writer>, Compactor) {
    let r = week_base_with(name, last);
    let w = r.open(Job::ListOnly);
    let (r, w, mut job) = job_on(r, w);
    job.settings.upper = true;
    (r, w, job)
}

/// The name ranges of the live current week files, in order.
pub(super) fn week_ranges(r: &Rig, id: &[u8; 16]) -> Vec<Option<(String, String)>> {
    let c = r.catalogue(id);
    let mut v: Vec<_> = c
        .live()
        .filter(|e| e.description.class == kvik_files::desc::FileClass::Current)
        .filter_map(|e| c.layout(e.description.file_ref()))
        .filter(|l| l.level == Level::Week as u8)
        .map(|l| l.name_range.clone())
        .collect();
    v.sort();
    v
}

pub(super) fn split_ranges() -> Vec<Option<(String, String)>> {
    ["a/b/note", "a/c/other"]
        .map(|n| Some((n.to_string(), n.to_string())))
        .to_vec()
}

/// Kills the side job at each file operation from `base` in turn, restarts, and checks the week ends as one week
/// file with no lower file, sound, and the log untouched.
/// With `cap`, the week ends as the split parts instead.
/// With `ends`, the job runs with those restored ends in force.
fn fault_loop(base: Rig, cap: Option<u64>, ends: &[kvik_log::setaside::RestoredEnd]) {
    let before = base.segments();
    let copy = |b: &Rig| Rig {
        fs: b.fs.snapshot(),
        clock: b.clock.clone(),
        dir: b.dir.clone(),
    };
    let mut n = 0;
    let mut completed = false;
    while !completed {
        let r = copy(&base);
        r.fs.crash_after(n);
        if let Ok(w) = r.try_open(Job::ListOnly)
            && w.manifest.as_ref().and_then(|m| m.slot.clone()).is_some()
        {
            let shared = Rig {
                fs: r.fs.clone(),
                clock: r.clock.clone(),
                dir: r.dir.clone(),
            };
            let (_, w, mut job) = job_on(shared, w);
            job.settings.upper = true;
            if let Some(c) = cap {
                job.settings.size_cap = c;
            }
            job.set_aside = Arc::new(kvik_log::setaside::SetAside::new(ends.to_vec()));
            for _ in 0..30 {
                if r.fs.crashed() {
                    break;
                }
                drive(&r, &mut job, 1);
            }
            completed = !r.fs.crashed();
            drop(job);
            drop(w);
        }
        r.fs.restart();
        let w = r.open(Job::ListOnly);
        let id = w.store_id;
        let (r, w, mut job) = job_on(r, w);
        job.settings.upper = true;
        if let Some(c) = cap {
            job.settings.size_cap = c;
        }
        job.set_aside = Arc::new(kvik_log::setaside::SetAside::new(ends.to_vec()));
        drive_until(&r, &mut job, "the week merged after restart", |r| {
            lower_in_week(r, &id) == 0
                && if cap.is_some() {
                    week_ranges(r, &id) == split_ranges()
                } else {
                    live_at(r, &id, Level::Week) > 0
                }
        });
        w.shutdown().unwrap();
        if cap.is_some() {
            assert_eq!(week_ranges(&r, &id), split_ranges(), "after a kill at {n}");
        } else {
            assert_eq!(
                live_at(&r, &id, Level::Week),
                1,
                "one week file after a kill at {n}"
            );
        }
        sound(&r, &id);
        let after = r.segments();
        for (name, bytes) in &before {
            assert_eq!(after.get(name), Some(bytes), "R-2 at {n}: {name}");
        }
        n += 1;
    }
    assert!(n > 10, "the loop reached past the open: {n}");
}

#[test]
fn with_release_on_the_week_waits_while_its_segments_are_in_the_local_log() {
    let (r, w, mut job) = week_due("week-release", true);
    job.settings.release_after = Some(Duration::from_secs(7 * 86_400));
    let id = w.store_id;
    drive(&r, &mut job, 30);
    assert_eq!(live_at(&r, &id, Level::Week), 0, "Q-3615");
    w.shutdown().unwrap();
}

pub(super) fn lower_in_week(r: &Rig, id: &[u8; 16]) -> usize {
    let c = r.catalogue(id);
    c.live()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .filter(|e| {
            c.layout(e.description.file_ref())
                .is_some_and(|l| l.level < Level::Week as u8 && l.period_start < WEEK)
        })
        .count()
}

/// A merged week, six runs of facts at one instant inside it, then a seventh segment sealed and listed but not run;
/// a day later.
fn late_base(name: &str) -> Rig {
    let (r, w, mut job) = week_due(name, true);
    let id = w.store_id;
    drive(&r, &mut job, 30);
    assert_eq!(live_at(&r, &id, Level::Week), 1);
    let series = define(&w);
    job.settings.upper = false;
    for k in 0..7 {
        let runs = lock(&job.report()).runs;
        let listed = r.listed(&id);
        let sealed = |w: &Writer| w.log().as_ref().unwrap().stats().sealed_segments;
        let n = sealed(&w);
        let late = Reading::new(series, Timestamp(3), Value::Text(format!("late-{k}")));
        wait(w.emit(&[late], Intent::Normal, true).unwrap());
        r.until("a segment sealed", || sealed(&w) > n);
        r.until("listed", || r.listed(&id) > listed);
        if k == 6 {
            break;
        }
        r.until("its run", || {
            drive(&r, &mut job, 1);
            lock(&job.report()).runs > runs
        });
    }
    assert_eq!(live_at(&r, &id, Level::Week), 1);
    assert!(lower_in_week(&r, &id) >= 6, "six late runs wait");
    drop(job);
    w.shutdown().unwrap();
    r.clock.advance(Duration::from_secs(86_400));
    r
}

#[test]
fn late_facts_in_a_merged_week_are_run_into_the_week_then_merged_with_its_week_file() {
    let r = late_base("late-merge");
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    let (r, w, mut job) = job_on(r, w);
    job.settings.upper = true;
    let before = lock(&job.report()).merges;
    drive(&r, &mut job, 60);
    let c = r.catalogue(&id);
    let shown: Vec<_> = c
        .live()
        .filter_map(|e| {
            c.layout(e.description.file_ref()).map(|l| {
                (
                    e.description.class,
                    l.level,
                    l.period_start / 86_400_000_000_000,
                    l.period_len / 86_400_000_000_000,
                    l.min_t,
                    l.max_reach,
                )
            })
        })
        .collect();
    assert!(
        lock(&job.report()).merges > before,
        "a late merge ran: {shown:?}"
    );
    w.shutdown().unwrap();
    let c = r.catalogue(&id);
    let end: Vec<_> = c
        .live()
        .filter_map(|e| {
            c.layout(e.description.file_ref()).map(|l| {
                (
                    e.description.class,
                    l.level,
                    l.period_start,
                    l.period_len,
                    l.min_t,
                    l.max_reach,
                )
            })
        })
        .collect();
    assert_eq!(live_at(&r, &id, Level::Week), 1, "{end:?} was {shown:?}");
    assert_eq!(lower_in_week(&r, &id), 0, "{end:?} was {shown:?}");
    sound(&r, &id);
}

#[test]
fn a_kill_at_any_file_operation_of_a_late_merge_leaves_a_store_that_merges_the_week_after_restart()
{
    fault_loop(late_base("late-faults"), None, &[]);
}

#[test]
fn a_log_directory_that_cannot_be_listed_leaves_no_input_counted_as_out_of_the_log() {
    let r = week_base("week-unlisted");
    let w = r.open(Job::ListOnly);
    let c = r.catalogue(&w.store_id);
    let live = |local| crate::durable::compact::merge_plan::live(&c, local, &[]);
    let files = live(None);
    assert!(!files.is_empty());
    assert!(files.iter().all(|f| !f.left_log), "Q-3615 fails closed");
    assert!(live(Some(&Default::default())).iter().all(|f| f.left_log));
    let release = crate::durable::compact::merge_plan::Upper {
        on: true,
        release: true,
    };
    let now = i64::MAX / 2;
    let plan = crate::durable::compact::merge_plan::next_merge(&files, now, release);
    assert!(plan.is_none_or(|p| p.level < Level::Week));
    w.shutdown().unwrap();
}

#[test]
fn a_damaged_part_of_a_split_week_is_repaired_as_that_part() {
    let (r, w, mut job) = week_due_with("week-split-repair", "a/c/other");
    job.settings.size_cap = 1;
    let id = w.store_id;
    drive_until(&r, &mut job, "the week split", |r| {
        week_ranges(r, &id) == split_ranges()
    });
    let holder = {
        let c = r.catalogue(&id);
        c.live()
            .filter(|e| e.description.class == kvik_files::desc::FileClass::Current)
            .filter(|e| {
                c.layout(e.description.file_ref())
                    .is_some_and(|l| l.level == Level::Week as u8)
            })
            .map(|e| (e.description.generation, e.description.file_id))
            .next()
            .unwrap()
    };
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&r, &mut job, 90);
    let report = job.report();
    let repaired = lock(&report).repaired;
    w.shutdown().unwrap();
    assert_eq!(repaired, 1);
    assert_eq!(week_ranges(&r, &id), split_ranges());
    sound(&r, &id);
}

#[test]
fn a_kill_at_any_file_operation_of_a_restored_merge_leaves_a_store_that_merges_the_week_after_restart()
 {
    let base = week_base("restored-faults");
    let w = base.open(Job::ListOnly);
    let end = restored_end(&base, &w.store_id).1;
    w.shutdown().unwrap();
    fault_loop(base, None, &[end]);
}

/// A live compacted file over more than one position, and a restore whose end lies inside it, claimed in a later
/// generation than the file's.
fn restored_end(r: &Rig, id: &[u8; 16]) -> ((u32, u64), kvik_log::setaside::RestoredEnd) {
    r.catalogue(id)
        .live()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .find_map(|e| {
            let d = &e.description;
            let (lo, hi) = d.range?;
            (lo < hi).then(|| {
                let end = kvik_log::setaside::RestoredEnd {
                    generation: d.generation + 1,
                    end: lo,
                };
                ((d.generation, d.file_id), end)
            })
        })
        .expect("a compacted file over more than one position")
}

/// The week store of `week_due` with a restored end inside one of its compacted files, made before the restore.
fn restored_due(name: &str) -> (Rig, Arc<Writer>, Compactor, (u32, u64)) {
    let (r, w, mut job) = week_due(name, true);
    let (file, end) = restored_end(&r, &w.store_id);
    job.set_aside = Arc::new(kvik_log::setaside::SetAside::new(vec![end]));
    (r, w, job, file)
}

#[test]
fn a_file_made_before_a_restore_is_merged_first_and_retired() {
    let (r, w, mut job, file) = restored_due("restored-merge");
    let id = w.store_id;
    let before = lock(&job.report()).merges;
    drive(&r, &mut job, 30);
    let merges = lock(&job.report()).merges;
    w.shutdown().unwrap();
    assert!(merges > before, "the restored merge published");
    let c = r.catalogue(&id);
    assert!(
        !c.live()
            .any(|e| (e.description.generation, e.description.file_id) == file),
        "the file made before the restore is retired"
    );
    sound(&r, &id);
}

/// The rig's clock starts on 2026-01-05 (day 20,458 since the epoch); weeks start on days divisible by seven.
const DAY: i64 = 86_400_000_000_000;

#[test]
fn a_fact_committed_at_the_instant_its_week_merges_is_run_into_the_week() {
    // Q-7679: the week of days 20,447..20,454 is due at day 20,468 exactly, the instant its last day would turn old
    // by age (strictly after); a fact committed then reaches the week only through the job's `weeks_merged`.
    let r = rig("late-instant");
    r.clock.advance(Duration::from_secs(9 * 86_400));
    super::super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.open(Job::ListOnly);
    super::super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    let id = w.store_id;
    let series = define(&w);
    let last_day = 20_453 * DAY;
    let (r, w, mut job) = job_on(r, w);
    job.settings.upper = true;
    let listed = r.listed(&id);
    emit(&w, series, last_day - DAY);
    seal_ticking(&r, &w, series, last_day + 3_600_000_000_000);
    listed_ticking(&r, &id, listed);
    r.until("the early run", || {
        drive(&r, &mut job, 1);
        lock(&job.report()).runs > 0
    });
    let now = r.clock.wall().0;
    let minute = 60_000_000_000;
    r.clock.advance(Duration::from_nanos(
        u64::try_from(20_468 * DAY - minute - now).unwrap(),
    ));
    drive(&r, &mut job, 1);
    assert_eq!(r.clock.wall().0, 20_468 * DAY);
    let shown = |r: &Rig| {
        let c = r.catalogue(&id);
        c.live()
            .filter_map(|e| c.layout(e.description.file_ref()))
            .map(|l| (l.level, l.period_start / DAY, l.period_len / DAY))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        live_at(&r, &id, Level::Week),
        1,
        "the week merged: {:?}",
        shown(&r)
    );
    let runs = lock(&job.report()).runs;
    let listed = r.listed(&id);
    seal_ticking(&r, &w, series, last_day + 7_200_000_000_000);
    listed_ticking(&r, &id, listed);
    r.until("the late run", || {
        drive(&r, &mut job, 1);
        lock(&job.report()).runs > runs
    });
    let l0: Vec<_> = shown(&r)
        .into_iter()
        .filter(|l| l.0 == Level::L0 as u8)
        .map(|l| (l.1, l.2))
        .collect();
    w.shutdown().unwrap();
    assert!(
        l0.contains(&(20_447, 7)),
        "the late run's file carries the week: {l0:?}"
    );
    assert!(!l0.contains(&(20_453, 1)), "not its day: {l0:?}");
}

/// `Rig::seal` for a log on the rig's clock: the clock moves while the segment waits to seal.
fn seal_ticking(r: &Rig, w: &Arc<Writer>, id: SeriesId, t: i64) {
    let n = |w: &Writer| w.log().as_ref().unwrap().stats().sealed_segments;
    let before = n(w);
    emit(w, id, t);
    r.until("a segment sealed", || {
        tick(r);
        n(w) > before
    });
}

/// Waits for a segment past `before` to be listed, moving the rig's clock: on it, a lister that found the manifest
/// busy is asked again only after a second of that clock (Q-8017).
fn listed_ticking(r: &Rig, id: &[u8; 16], before: usize) {
    r.until("listed", || {
        tick(r);
        r.listed(id) > before
    });
}

/// `drive` a minute at a time until `done`: a step that finds the manifest driven by another thread waits a minute of
/// the rig's clock, and a fixed count of minutes can pass within one such hold on a loaded machine (Q-8017).
pub(super) fn drive_until(r: &Rig, job: &mut Compactor, what: &str, done: impl Fn(&Rig) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        drive(r, job, 1);
        if done(r) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: the job has {} over {:?}",
            job.state_for_test(),
            shown(&r.catalogue(&job.store_id))
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The compacted files, each with its id, level, period, inputs, and the epoch that retired it.
fn shown(c: &Catalogue) -> Vec<String> {
    let of = |e: &kvik_files::catalogue::FileEntry| {
        let l = c.layout(e.description.file_ref())?;
        let inputs: Vec<u64> = e.description.inputs.iter().map(|i| i.file_id).collect();
        Some(format!(
            "{} at level {} from {} for {}, of {inputs:?}, retired {:?}",
            e.description.file_id, l.level, l.period_start, l.period_len, e.retired
        ))
    };
    c.files().filter_map(of).collect()
}
