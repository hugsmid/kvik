//! A release across a merge of one of the segment's holders (Q-4464; chunk track design §6.5, X-1): the merge
//! publishes at each point of the release's schedule, on a hand-stepped job with `log.release_after` set. The hour
//! merge retires H1 into H4 and leaves H2 live, so the lowest segment has one merged and one unmerged holder.

use kvik_log::fs::Fs;
use proptest::prelude::*;

use super::merges::{drive, sound};
use super::*;
use crate::durable::read::source::{Pass, Read, Source};

// Two hours, so the hour merge of an L0 holder (due at an hour old) can publish before the hold ends.
const AFTER: Duration = Duration::from_secs(2 * 3_600);
// The job starts this long after the holders' publish, so its grace hour ends after their hold and the read-back.
const LATE_START: Duration = Duration::from_secs(110 * 60);

struct Stepped {
    r: Rig,
    w: Arc<Writer>,
    job: Compactor,
    id: [u8; 16],
    series: SeriesId,
    segs0: Vec<String>,
    initial: usize,
}

/// What one release step did, read from its effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Read,
    Recorded,
    Unlinked,
    Waits(Option<&'static str>),
}

fn rows(w: &Arc<Writer>) -> usize {
    let all: Vec<u32> = (0..64).collect();
    let reader = w.reader().unwrap();
    let v = reader.snapshot().unwrap();
    let pass = Pass {
        series: &all,
        from: i64::MIN,
        to: i64::MAX,
        above: None,
        upto: v.cut().durable,
        revisions: false,
    };
    match reader.chunk_source(&v, false).read(&pass, u64::MAX / 4, 0) {
        Ok(Read::Rows(rows)) => rows.len(),
        other => panic!("{other:?}"),
    }
}

fn clear_leases(r: &Rig) {
    let dir = r.dir.join(kvik_log::store::LEASES_DIR);
    for e in r.fs.read_dir(&dir).unwrap_or_default() {
        let _ = r.fs.remove_file(&dir.join(e.name));
    }
}

/// A job on the rig's clock with `release_after` of two hours over the open writer's slot.
fn job_for(r: &Rig, w: &Writer) -> Compactor {
    let ctx = Handle::default();
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let _ = ctx.set(crate::durable::manifest::listing::Ctx {
        slot,
        watch: w.log().as_ref().unwrap().watch(),
    });
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let clock: Arc<dyn Clock> = Arc::new(crate::durable::LogClock::new(Arc::new(r.clock.clone())));
    crate::durable::LOG_ON_ENV_CLOCK.set(false);
    Compactor::new(Parts {
        lister: Lister::new(
            Handle::default(),
            fs.clone(),
            r.dir.join(LOG_DIR),
            clock.clone(),
        ),
        ctx,
        fs,
        dir: r.dir.clone(),
        store_id: w.store_id,
        generation: 1,
        clock,
        engine: Arc::new(r.clock.clone()),
        set_aside: Arc::new(SetAside::new(vec![])),
        env_clock: Arc::new(r.clock.clone()),
        boot_id: [0; 16],
        latch: Default::default(),
        gauge: Default::default(),
        copy: crate::durable::repair_copy::Shared::unset(),
        settings: Settings {
            enabled: true,
            run_bytes: 64 << 20,
            memory: 32 << 20,
            held: false,
            disk_critical: 0,
            disk_low: (0, 0),
            segment_size: 0,
            started: 0,
            release_after: Some(AFTER),
            upper: false,
            size_cap: crate::durable::compact::merge::SIZE_CAP,
        },
    })
}

/// Three compacted segments with two L0 holders and leases cleared: the store, the clock's start, its monotonic
/// reading and the row count, made once for every case.
fn base() -> &'static (MemFs, PathBuf, Timestamp, crate::env::Monotonic, usize) {
    static BASE: std::sync::OnceLock<(MemFs, PathBuf, Timestamp, crate::env::Monotonic, usize)> =
        std::sync::OnceLock::new();
    BASE.get_or_init(|| {
        let r = listed_store("release-merge");
        let w = r.open(Job::On);
        let id = w.store_id;
        r.until("caught up", || r.caught_up(&id));
        w.shutdown().unwrap();
        let w = r.open(Job::ListOnly);
        let initial = rows(&w);
        w.shutdown().unwrap();
        clear_leases(&r);
        let mono = crate::env::Clock::monotonic(&r.clock);
        let start = Timestamp(r.clock.wall().0 - i64::try_from(mono.0).unwrap());
        (r.fs.snapshot(), r.dir.clone(), start, mono, initial)
    })
}

/// The base store on its own file system and clock, the job about to start its first release.
fn stepped() -> Stepped {
    let (fs, dir, start, mono, initial) = base();
    let clock = ManualClock::new(*start);
    clock.advance(Duration::from_nanos(mono.0));
    let r = Rig {
        fs: fs.snapshot(),
        clock,
        dir: dir.clone(),
    };
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    let series = define(&w);
    r.clock.advance(LATE_START);
    let job = job_for(&r, &w);
    let segs0 = r.segments().into_keys().collect();
    Stepped {
        r,
        w,
        job,
        id,
        series,
        segs0,
        initial: *initial,
    }
}

impl Stepped {
    fn unlinked(&self) -> usize {
        let now = self.r.segments();
        self.segs0.iter().filter(|s| !now.contains_key(*s)).count()
    }

    /// Live compacted files meeting the lowest listed segment's range, with their device read-back counts.
    fn lowest_holders(&self) -> Vec<(u64, u64)> {
        let c = self.r.catalogue(&self.id);
        let seg = c
            .files()
            .filter(|f| f.description.kind == kind::LOG_SEGMENT)
            .filter_map(|f| f.description.range)
            .min()
            .unwrap();
        c.live()
            .filter(|f| f.description.kind == kind::COMPACTED)
            .filter(|f| {
                f.description
                    .range
                    .is_some_and(|(a, b)| a <= seg.1 && seg.0 <= b)
            })
            .map(|f| {
                let id = f.description.file_ref().file_id;
                let p =
                    crate::durable::compact::final_path(&self.r.dir, f.description.generation, id);
                (id, self.r.fs.cache_drops(&p))
            })
            .collect()
    }

    fn released(&self) -> usize {
        self.r.catalogue(&self.id).released().len()
    }

    /// One release step, a minute after the last one that waited.
    fn release(&mut self) -> Step {
        let (rec, unl) = (self.released(), self.unlinked());
        when_free(&mut self.job, Compactor::release_step);
        let now = kvik_log::writer::Clock::monotonic(&*self.job.clock);
        if self.unlinked() > unl {
            Step::Unlinked
        } else if self.released() > rec {
            Step::Recorded
        } else if self.job.release_at == Some(now) {
            Step::Read
        } else {
            self.r.clock.advance(Duration::from_secs(60));
            let why = lock(&self.job.report).release.awaiting_why.clone();
            Step::Waits(match why.as_deref() {
                Some("Hold") => Some("Hold"),
                Some("Grace") => Some("Grace"),
                _ => None,
            })
        }
    }

    /// Release steps until `until` says the schedule's point is reached, none of them unlinking.
    fn release_until(&mut self, mut until: impl FnMut(Step) -> bool) {
        for _ in 0..400 {
            let s = self.release();
            assert_ne!(s, Step::Unlinked, "unlinked before the merge");
            if until(s) {
                return;
            }
        }
        panic!("the schedule's point was not reached");
    }

    /// A newly sealed segment gives the partition a third L0 file; the hour merge of H1 publishes.
    fn merge(&mut self) -> usize {
        let n = self.r.listed(&self.id);
        self.r.seal(&self.w, self.series, 6);
        self.r.until("listed", || self.r.listed(&self.id) > n);
        self.job.state = State::Plan;
        let rep = self.job.report.clone();
        let merges = || lock(&rep).merges;
        let before = merges();
        let slot = self
            .w
            .manifest
            .as_ref()
            .and_then(|m| m.slot.clone())
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while merges() == before {
            assert!(std::time::Instant::now() < deadline, "the merge published");
            // The writer's thread drives the slot in real time; neither stepping nor the clock moves while it
            // holds it, so the schedule cannot depend on how fast that thread runs.
            if slot.drive().is_err() {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            if self.job.next() == Next::Idle {
                self.r.clock.advance(Duration::from_secs(60));
            } else {
                self.job.step();
            }
        }
        self.unlinked()
    }

    /// After the merge: nothing more is unlinked inside the merged hold; where the segments leave, each of the
    /// lowest segment's two live holders is read back after that hold (Q-7305); the store stays sound.
    fn finish(mut self, at_merge: usize, leaves: bool) -> u64 {
        for _ in 0..AFTER.as_secs() / 60 - 1 {
            drive(&self.r, &mut self.job, 1);
            sound(&self.r, &self.id);
            assert_eq!(self.unlinked(), at_merge, "unlinked inside the merged hold");
        }
        if leaves {
            let before = self.lowest_holders();
            assert_eq!(before.len(), 2, "the merge left a second live holder");
            for _ in 0..240 {
                drive(&self.r, &mut self.job, 1);
                if self.unlinked() > at_merge {
                    break;
                }
            }
            assert!(
                self.unlinked() > at_merge,
                "the segments leave after the read-back"
            );
            for ((id, b), (_, a)) in before.iter().zip(self.lowest_holders()) {
                assert!(
                    a > *b,
                    "holder {id} was not read back after the merged hold"
                );
            }
        }
        for _ in 0..24 {
            drive(&self.r, &mut self.job, 10);
            sound(&self.r, &self.id);
        }
        let held = lock(&self.job.report).release.held_at_unlink;
        drop(self.job);
        self.w.shutdown().unwrap();
        let w = self.r.open(Job::ListOnly);
        assert_eq!(
            rows(&w),
            self.initial + 1,
            "every row and the one emitted here"
        );
        w.shutdown().unwrap();
        sound(&self.r, &self.id);
        held
    }
}

fn is_read(s: Step) -> bool {
    s == Step::Read
}

#[test]
fn a_merge_inside_the_hold_before_any_read_back_reads_back_both_live_holders_after_the_merged_hold()
{
    let mut s = stepped();
    let at = s.merge();
    assert_eq!(at, 0);
    s.finish(at, true);
}

#[test]
fn a_merge_between_the_hold_and_the_read_back_reads_back_both_live_holders_after_the_merged_hold() {
    let mut s = stepped();
    s.release_until(is_read);
    let at = s.merge();
    s.finish(at, true);
}

#[test]
fn a_merge_between_the_read_back_and_the_unlink_reads_back_both_live_holders_again() {
    let mut s = stepped();
    let mut read = false;
    s.release_until(|st| {
        read |= is_read(st);
        read && st == Step::Waits(Some("Grace"))
    });
    assert_eq!(s.released(), 0, "no record yet");
    let at = s.merge();
    s.finish(at, true);
}

#[test]
fn a_merge_after_the_residence_record_holds_the_unlink_and_reads_back_both_live_holders() {
    let mut s = stepped();
    s.release_until(|st| st == Step::Recorded);
    let at = s.merge();
    assert_eq!(at, 0);
    assert!(
        s.finish(at, true) > 0,
        "the recorded segment was held at the unlink"
    );
}

/// Crash points of schedule (d) only: schedules (a) to (c) have no residence record to crash around.
#[test]
fn a_crash_after_the_record_and_a_merge_publish_loses_no_position_and_keeps_the_merged_hold() {
    let mut base = stepped();
    base.release_until(|st| st == Step::Recorded);
    base.merge();
    let (id, initial) = (base.id, base.initial);
    let wall = base.r.clock.wall();
    let mono = crate::env::Clock::monotonic(&base.r.clock);
    let start = Timestamp(wall.0 - i64::try_from(mono.0).unwrap());
    let segs0_names: Vec<_> = base.r.segments().into_keys().collect();
    let segs0 = segs0_names.len();
    let held = |r: &Rig| r.clock.wall().0 - wall.0 < i64::try_from(AFTER.as_nanos()).unwrap();
    let check_hold = |r: &Rig| {
        assert!(
            !held(r) || r.segments().len() == segs0,
            "a segment left inside the merged hold"
        );
    };
    let mut n = 0;
    let mut unlinked = false;
    let mut last_done = Vec::new();
    loop {
        // Each crash point starts at the merge publish on its own clock, so every one crashes inside the hold.
        let clock = ManualClock::new(start);
        clock.advance(Duration::from_nanos(mono.0));
        let r = Rig {
            fs: base.r.fs.snapshot(),
            clock,
            dir: base.r.dir.clone(),
        };
        let crashed = match r.try_open(Job::ListOnly) {
            Ok(w) => {
                let mut job = job_for(&r, &w);
                await_segment_ahead(&r);
                r.fs.crash_after(n);
                for _ in 0..400 {
                    drive(&r, &mut job, 1);
                    if r.fs.crashed() {
                        break;
                    }
                    check_hold(&r);
                    if r.segments().len() < segs0 {
                        break;
                    }
                }
                let crashed = r.fs.crashed();
                last_done.extend(crashed_after(&r.fs));
                unlinked = !crashed && r.segments().len() < segs0;
                drop(job);
                drop(w);
                crashed
            }
            Err(_) => true,
        };
        r.fs.restart();
        let w = r.open(Job::ListOnly);
        sound(&r, &id);
        let mut job = job_for(&r, &w);
        for _ in 0..400 {
            drive(&r, &mut job, 1);
            check_hold(&r);
        }
        drop(job);
        sound(&r, &id);
        assert_eq!(
            rows(&w),
            initial + 1,
            "a crash after {n} operations lost a position"
        );
        w.shutdown().unwrap();
        if !crashed {
            break;
        }
        n += 1;
    }
    assert!(unlinked, "the uncrashed run reached the unlink");
    assert!(n > 0, "a crash point before the unlink");
    assert!(
        last_done.contains(&(FaultOp::Write, MANIFEST.into())),
        "no crash between a manifest write and its sync: {last_done:?}"
    );
    assert!(
        segs0_names
            .iter()
            .any(|s| last_done.contains(&(FaultOp::Remove, s.clone()))),
        "no crash between a segment's unlink and the directory sync: {last_done:?}"
    );
    drop(base.job);
    base.w.shutdown().unwrap();
}

/// A counterexample under load: the merge waited on a deadline the clock never reached.
#[test]
fn a_merge_after_61_release_steps_publishes() {
    after_steps(61);
}

fn after_steps(k: usize) {
    let mut s = stepped();
    let mut i = 0;
    let mut unlinked = false;
    while i < k && !unlinked {
        unlinked = s.release() == Step::Unlinked;
        i += 1;
    }
    let at = s.merge();
    s.finish(at, !unlinked);
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// Steps past 129 repeat the last schedule, nothing being left to release.
    #[test]
    fn a_merge_after_any_release_step_loses_no_position(k in 0usize..130) {
        after_steps(k);
    }
}
