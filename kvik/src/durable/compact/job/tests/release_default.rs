use super::*;

const DAY: Duration = Duration::from_secs(24 * 3_600);

/// Q-7061, Q-4253, Q-4465: a store on the default config frees its log down to the floor (one sealed segment) over
/// stepped days while one reader makes no call and another keeps its lease alive; both then read clean.
#[test]
fn release_is_on_by_default_and_frees_log_past_an_idle_reader() {
    let on = StoreConfig::default().compaction(CompactionConfig::default().enabled(true));
    assert_eq!(on.log.release_after, Some(7 * DAY));
    assert_eq!(Settings::of(&on, true, 0).release_after, Some(7 * DAY));
    let r = listed_store("release-default");
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.open(Job::On);
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    let id = w.store_id;
    r.until("caught up", || {
        r.clock.advance(Duration::from_secs(60));
        r.caught_up(&id)
    });
    let idle = w.reader().unwrap();
    let kept_alive = w.reader().unwrap();
    let before = r.segments();
    assert!(before.len() > 1, "more than the floor to release");
    for _ in 0..30 {
        r.clock.advance(DAY);
        w.settle_job().unwrap();
    }
    let mut task = Shared(w.job_task.clone().unwrap());
    r.until("released to the floor", || {
        for _ in 0..LOOK {
            r.clock.advance(RETRY);
            drive(&mut task);
        }
        kept_alive.snapshot().unwrap();
        r.segments().len() == 1
    });
    idle.refresh().unwrap();
    idle.find_losses().unwrap();
    kept_alive.refresh().unwrap();
    kept_alive.find_losses().unwrap();
    w.shutdown().unwrap();
    r.check(&id);
}

/// Q-4544: the job hands the clock's synchronisation to the release check, so an unsynchronised clock releases
/// nothing however long it runs, and release follows once the clock is synchronised.
#[test]
fn an_unsynchronised_clock_holds_release_as_the_job_runs() {
    let r = listed_store("release-unsynchronised");
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.open(Job::Release);
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    let id = w.store_id;
    r.until("caught up", || {
        r.clock.advance(Duration::from_secs(60));
        r.caught_up(&id)
    });
    let own = w.reader().unwrap();
    own.refresh().unwrap();
    r.clock.set_synchronised(false);
    let before = r.segments();
    let job = w.job.clone().unwrap();
    r.clock.advance(2 * DAY);
    let mut task = Shared(w.job_task.clone().unwrap());
    r.until("the release held as unsynchronised", || {
        for _ in 0..LOOK {
            r.clock.advance(RETRY);
            drive(&mut task);
        }
        own.refresh().unwrap();
        let st = lock(&job).release.clone();
        assert_eq!(st.released_segments, 0);
        st.awaiting_why
            .as_deref()
            .is_some_and(|w| w.starts_with("Unsynchronised"))
    });
    assert!(
        w.stats()
            .maintenance
            .awaiting_release
            .is_some_and(|x| x.starts_with("Unsynchronised")),
        "the health link"
    );
    assert_eq!(r.segments(), before);
    r.clock.set_synchronised(true);
    r.until("a segment released once synchronised", || {
        for _ in 0..LOOK {
            r.clock.advance(RETRY);
            drive(&mut task);
        }
        own.refresh().unwrap();
        lock(&job).release.released_segments > 0
    });
    w.shutdown().unwrap();
}

/// The epoch the store reader's own lease names; panics when it has none, so an assertion cannot pass on nothing.
pub(super) fn own_lease_epoch(
    r: &Rig,
    id: &[u8; 16],
    reader: &crate::durable::reader::DurableReader,
) -> u64 {
    let own = reader.lease_id().expect("the store reader has a lease");
    kvik_log::lease::read_leases(&r.fs, &r.dir.join(kvik_log::store::LEASES_DIR), id)
        .unwrap()
        .into_iter()
        .find(|(l, _)| *l == own)
        .and_then(|(_, s)| s)
        .expect("the store reader's lease file is valid")
        .epoch
}

/// Reader cuts design B-17: without the announce after the residence record the writer's reader keeps the epoch of
/// the start in its lease and the unlink waits for ever. The quick path keeps the superseded cut until the view is
/// half a lease old (N1), hence the clock step.
#[test]
fn a_residence_record_reaches_the_store_readers_lease_within_half_a_lease() {
    let r = listed_store("release-announce");
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.open(Job::Release);
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    let id = w.store_id;
    r.until("caught up", || {
        r.clock.advance(Duration::from_secs(60));
        r.caught_up(&id)
    });
    let own = w.reader().unwrap();
    own.refresh().unwrap();
    let before = r.segments();
    let job = w.job.clone().unwrap();
    r.clock.advance(2 * DAY);
    let mut task = Shared(w.job_task.clone().unwrap());
    r.until("a segment released", || {
        for _ in 0..LOOK {
            r.clock.advance(RETRY);
            drive(&mut task);
        }
        own.refresh().unwrap();
        lock(&job).release.released_segments > 0
    });
    assert!(
        r.segments().len() < before.len(),
        "unlinked while the store runs"
    );
    let announced = w.published.epoch();
    own.refresh().unwrap();
    r.clock
        .advance(super::super::super::super::READER_LEASE / 2 + Duration::from_secs(60));
    own.refresh().unwrap();
    let held = own_lease_epoch(&r, &id, &own);
    assert!(held >= announced, "{held} below {announced}");
    w.shutdown().unwrap();
}

/// Q-7485: the job hands the latch's damaged holders to the executor, so a release with every holder damaged
/// unlinks nothing.
#[test]
fn a_release_with_every_holder_marked_damaged_unlinks_nothing_as_the_job_runs() {
    let r = listed_store("release-damaged-holders");
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.open(Job::Release);
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    let id = w.store_id;
    r.until("caught up", || {
        r.clock.advance(Duration::from_secs(60));
        r.caught_up(&id)
    });
    // Their repair is taken as tried, or the mark has the job make them again (Q-13112).
    let c = r.catalogue(&id);
    let holders = c.live().map(|e| &e.description);
    for d in holders.filter(|d| d.kind == kind::COMPACTED) {
        let mut job = lock(w.job_task.as_ref().unwrap());
        job.repairs_tried.insert(d.file_ref());
        w.latch
            .mark_damaged((d.generation, d.file_id), "marked by the test".into());
    }
    let own = w.reader().unwrap();
    own.refresh().unwrap();
    let before = r.segments();
    let job = w.job.clone().unwrap();
    r.clock.advance(2 * DAY);
    let mut task = Shared(w.job_task.clone().unwrap());
    r.until("the release held by a damaged holder", || {
        for _ in 0..LOOK {
            r.clock.advance(RETRY);
            drive(&mut task);
        }
        own.refresh().unwrap();
        let st = lock(&job).release.clone();
        assert_eq!(st.released_segments, 0);
        st.awaiting_why
            .as_deref()
            .is_some_and(|w| w.starts_with("HolderNotLive"))
    });
    assert_eq!(lock(&job).release.released_segments, 0);
    assert_eq!(r.segments(), before);
    w.shutdown().unwrap();
}

/// A reader in another process (its own `Env`, no writer handle) across the default release (Q-7171, Q-4511).
mod another_process {
    use super::*;
    use crate::durable::read::source::{Pass, Read, Source};
    use crate::durable::reader::DurableReader;

    const HALF_HOUR: Duration = Duration::from_secs(30 * 60);

    fn rows_of(reader: &DurableReader) -> usize {
        reader.refresh().unwrap();
        let v = reader.snapshot().unwrap();
        let all: Vec<u32> = (0..64).collect();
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

    fn open_reader(r: &Rig) -> DurableReader {
        let mut env = Env::test(r.clock.clone());
        env.fs = Arc::new(r.fs.clone());
        DurableReader::open(&r.dir, &env, HALF_HOUR, HALF_HOUR).unwrap()
    }

    /// Runs the default store to its floor; `snapshots` makes the other reader take a snapshot each round.
    /// Returns the other reader's row count before and after.
    fn across_release(name: &str, snapshots: bool) -> (usize, usize) {
        let r = listed_store(name);
        crate::durable::LOG_ON_ENV_CLOCK.set(true);
        let w = r.open(Job::On);
        crate::durable::LOG_ON_ENV_CLOCK.set(false);
        let id = w.store_id;
        r.until("caught up", || {
            r.clock.advance(Duration::from_secs(60));
            r.caught_up(&id)
        });
        let other = open_reader(&r);
        let own = w.reader().unwrap();
        let before = rows_of(&other);
        assert_eq!(before, rows_of(&own));
        assert!(r.segments().len() > 1, "more than the floor to release");
        for _ in 0..30 {
            r.clock.advance(DAY);
            w.settle_job().unwrap();
            if snapshots {
                other.snapshot().unwrap();
            }
        }
        let mut task = Shared(w.job_task.clone().unwrap());
        r.until("released to the floor", || {
            for _ in 0..LOOK {
                r.clock.advance(RETRY);
                drive(&mut task);
            }
            own.snapshot().unwrap();
            if snapshots {
                other.snapshot().unwrap();
            }
            r.segments().len() == 1
        });
        let after = rows_of(&other);
        other.find_losses().unwrap();
        assert_eq!(other.found_lost(), 0);
        assert!(other.losses().unwrap().is_empty());
        assert_eq!(
            rows_of(&open_reader(&r)),
            before,
            "a reader opened after the release"
        );
        w.shutdown().unwrap();
        r.check(&id);
        (before, after)
    }

    #[test]
    fn a_reader_of_another_process_that_makes_no_call_reads_every_row_after_the_default_release() {
        let (before, after) = across_release("release-default-other-idle", false);
        assert!(before >= 4);
        assert_eq!(after, before);
    }

    #[test]
    fn a_reader_of_another_process_taking_snapshots_reads_every_row_after_the_default_release() {
        let (before, after) = across_release("release-default-other-snapshots", true);
        assert!(before >= 4);
        assert_eq!(after, before);
    }
}

/// A chunk job kept due on every turn (as under clock jumps on a busy store) still gives release a turn each cycle,
/// so the log is freed to the floor within a bounded number of steps.
#[test]
fn release_progresses_while_the_chunk_job_stays_due() {
    let r = listed_store("release-fairness");
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.open(Job::On);
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    let id = w.store_id;
    r.until("caught up", || {
        r.clock.advance(Duration::from_secs(60));
        r.caught_up(&id)
    });
    let kept_alive = w.reader().unwrap();
    assert!(r.segments().len() > 1, "more than the floor to release");
    for _ in 0..30 {
        r.clock.advance(DAY);
        w.settle_job().unwrap();
    }
    let mut task = Shared(w.job_task.clone().unwrap());
    let mut after_release_turn = false;
    let mut bound_checks = 0;
    for _ in 0..2_000 {
        r.clock.advance(RETRY);
        for _ in 0..LOOK {
            {
                let mut j = lock(&task.0);
                if let State::Wait { appended, .. } = j.state {
                    j.state = State::Wait {
                        appended,
                        until: Some(Duration::ZERO),
                    };
                }
            }
            let next = task.next();
            if after_release_turn {
                assert!(
                    !matches!(lock(&task.0).state, State::Wait { .. }),
                    "a second release turn before the job planned"
                );
                bound_checks += 1;
            }
            if next == Next::Idle {
                break;
            }
            let was_waiting = matches!(lock(&task.0).state, State::Wait { .. });
            task.step();
            after_release_turn = was_waiting && matches!(lock(&task.0).state, State::Wait { .. });
        }
        kept_alive.snapshot().unwrap();
        if r.segments().len() == 1 {
            break;
        }
    }
    assert_eq!(
        r.segments().len(),
        1,
        "release starved behind a due chunk job"
    );
    assert!(bound_checks > 0, "no release turn was observed");
    kept_alive.refresh().unwrap();
    w.shutdown().unwrap();
    r.check(&id);
}

#[test]
fn a_release_step_that_fails_shows_in_the_maintenance_statistics() {
    let r = listed_store("release-errors");
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.open(Job::Release);
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    let id = w.store_id;
    r.until("caught up", || {
        r.clock.advance(Duration::from_secs(60));
        r.caught_up(&id)
    });
    assert_eq!(w.stats().maintenance.release_errors, 0);
    r.fs.fail_nth(
        kvik_log::fs::FaultOp::Read,
        DATA_DIR,
        0,
        std::io::ErrorKind::Other,
    );
    r.clock.advance(2 * DAY);
    let mut task = Shared(w.job_task.clone().unwrap());
    let own = w.reader().unwrap();
    r.until("a release step failed", || {
        for _ in 0..LOOK {
            r.clock.advance(RETRY);
            drive(&mut task);
        }
        own.refresh().unwrap();
        w.stats().maintenance.release_errors > 0
    });
    assert_eq!(w.stats().maintenance.release_errors, 1);
    w.shutdown().unwrap();
}
