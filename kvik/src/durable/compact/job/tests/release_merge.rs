//! A release across a merge of the segment's holders (Q-4464; chunk track design §6.5, X-1): the merge publishes
//! at each point of the release's schedule, on a hand-stepped job with `log.release_after` set.

use kvik_log::fs::Fs;
use proptest::prelude::*;

use super::merges::{drive, sound};
use super::*;
use crate::durable::read::source::{Pass, Read, Source};

// Two hours, so the hour merge of the L0 holders (due at an hour old) can publish before the hold ends.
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
        settings: Settings {
            enabled: true,
            run_bytes: 64 << 20,
            memory: 32 << 20,
            held: false,
            disk_critical: 0,
            segment_size: 0,
            started: 0,
            release_after: Some(AFTER),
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

    fn released(&self) -> usize {
        self.r.catalogue(&self.id).released().len()
    }

    /// One release step, a minute after the last one that waited.
    fn release(&mut self) -> Step {
        let (rec, unl) = (self.released(), self.unlinked());
        self.job.release_step();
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

    /// A newly sealed segment gives the partition a third L0 file; the hour merge of the holders publishes.
    fn merge(&mut self) -> usize {
        let n = self.r.listed(&self.id);
        self.r.seal(&self.w, self.series, 6);
        self.r.until("listed", || self.r.listed(&self.id) > n);
        self.job.state = State::Plan;
        let rep = self.job.report.clone();
        let merges = || lock(&rep).merges;
        let before = merges();
        let mut steps = 0;
        while merges() == before {
            assert!(steps < 400, "the merge published");
            // A job waiting on a deadline (a driven slot, a retry) moves only with the clock.
            if self.job.next() == Next::Idle {
                self.r.clock.advance(Duration::from_secs(60));
            } else {
                self.job.step();
            }
            steps += 1;
        }
        self.unlinked()
    }

    /// After the merge: nothing more is unlinked inside the merged holder's hold, the segments leave once its own
    /// read-back after the hold has passed, the store stays sound and a restart reads every row.
    fn finish(mut self, at_merge: usize, leaves: bool) -> u64 {
        for _ in 0..AFTER.as_secs() / 60 - 1 {
            drive(&self.r, &mut self.job, 1);
            sound(&self.r, &self.id);
            assert_eq!(
                self.unlinked(),
                at_merge,
                "unlinked inside the merged holder's hold"
            );
        }
        for _ in 0..24 {
            drive(&self.r, &mut self.job, 10);
            sound(&self.r, &self.id);
        }
        assert!(
            !leaves || self.unlinked() > at_merge,
            "the segments leave after the merged holder's read-back"
        );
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
fn a_merge_of_the_holders_before_the_hold_starts_the_release_waits_out_the_merged_holders_hold() {
    let mut s = stepped();
    let at = s.merge();
    assert_eq!(at, 0);
    s.finish(at, true);
}

#[test]
fn a_merge_of_the_holders_between_the_hold_and_the_read_back_the_release_reads_back_the_merged_holder()
 {
    let mut s = stepped();
    s.release_until(is_read);
    let at = s.merge();
    s.finish(at, true);
}

#[test]
fn a_merge_of_the_holders_between_the_read_back_and_the_unlink_the_release_reads_back_the_merged_holder()
 {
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
fn a_merge_of_the_holders_after_the_residence_record_the_release_holds_at_the_unlink() {
    let mut s = stepped();
    s.release_until(|st| st == Step::Recorded);
    let at = s.merge();
    assert_eq!(at, 0);
    assert!(
        s.finish(at, true) > 0,
        "the recorded segment was held at the unlink"
    );
}

#[test]
fn a_crash_between_a_merge_publish_and_the_release_unlink_loses_no_position() {
    let mut base = stepped();
    base.release_until(|st| st == Step::Recorded);
    base.merge();
    let (id, initial) = (base.id, base.initial);
    let mut n = 0;
    loop {
        let r = Rig {
            fs: base.r.fs.snapshot(),
            clock: base.r.clock.clone(),
            dir: base.r.dir.clone(),
        };
        let crashed = match r.try_open(Job::ListOnly) {
            Ok(w) => {
                let mut job = job_for(&r, &w);
                r.fs.crash_after(n);
                let segs = r.segments().len();
                for _ in 0..400 {
                    drive(&r, &mut job, 1);
                    if r.fs.crashed() || r.segments().len() < segs {
                        break;
                    }
                }
                let crashed = r.fs.crashed();
                drop(job);
                drop(w);
                crashed
            }
            Err(_) => true,
        };
        r.fs.restart();
        let w = r.open(Job::ListOnly);
        let mut job = job_for(&r, &w);
        drive(&r, &mut job, 400);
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
    assert!(n > 3, "the loop reached the unlink: {n}");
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

    /// The merge publishes after any number of release steps: nothing is unlinked inside the merged holder's hold
    /// and every row survives.
    #[test]
    fn a_merge_of_the_holders_after_any_release_step_loses_no_position(k in 0usize..200) {
        after_steps(k);
    }
}
