//! What counts as a stall, since when, and when an at-once stall ends (Q-11552): only a step that finds nothing to do.

use std::collections::VecDeque;

use super::*;
use crate::types::{Reading, Value};

#[test]
fn stalled_counts_from_the_first_failure_and_at_once_for_a_stuck_one() {
    let hour = Duration::from_secs(3_600);
    let mut s = Shared::default();
    assert_eq!(stalled(&s, hour * 5, hour), None);
    s.progress.failing_since = Some(hour);
    s.progress.last_error = Some("down".into());
    assert_eq!(stalled(&s, hour * 2 - Duration::from_nanos(1), hour), None);
    assert_eq!(stalled(&s, hour * 2, hour), Some((hour, "down".into())));
    s.progress.failing_since = None;
    let nine = Duration::from_secs(9);
    s.stuck = Some((nine, "bad".into()));
    assert_eq!(stalled(&s, nine, hour), Some((nine, "bad".into())));
    let five = Duration::from_secs(5);
    s.progress.failing_since = Some(five);
    assert_eq!(stalled(&s, nine, hour), Some((five, "bad".into())));
}

#[test]
fn of_a_long_step_and_a_failure_that_both_stall_the_earlier_start_is_told() {
    let hour = Duration::from_secs(3_600);
    let secs = Duration::from_secs;
    let mut s = Shared {
        step_since: Some(secs(5)),
        ..Shared::default()
    };
    let long = |at| Some((at, LONG_STEP.to_owned()));
    assert_eq!(stalled(&s, hour + secs(4), hour), None);
    assert_eq!(stalled(&s, hour + secs(5), hour), long(secs(5)));
    s.progress.last_error = Some("down".into());
    s.progress.failing_since = Some(secs(7));
    assert_eq!(stalled(&s, hour * 2, hour), long(secs(5)));
    s.progress.failing_since = Some(secs(3));
    assert_eq!(stalled(&s, hour * 2, hour), Some((secs(3), "down".into())));
}

#[test]
fn only_a_failure_no_retry_mends_stalls_at_once() {
    let file = FileRef {
        kind: kind::LOG_SEGMENT,
        file_id: 1,
    };
    assert!(unmendable(&UploadError::LocalHash { file }));
    assert!(unmendable(&UploadError::TooLarge { file, size: 1 }));
    assert!(unmendable(&UploadError::ForeignClaim {
        generation: 1,
        key: "k".into()
    }));
    assert!(unmendable(&UploadError::MarkerVersion {
        sequence: 1,
        version: 9
    }));
    assert!(unmendable(&UploadError::Object {
        key: "k".into(),
        reason: "x".into()
    }));
    assert!(unmendable(&UploadError::Envelope(
        EnvelopeError::TooLarge { size: 1 }
    )));
    assert!(unmendable(&UploadError::Verify(VerifyError::Reported {
        key: "k".into(),
        expected: Stored::new(1, [0; 32]),
        reported: None,
    })));
    assert!(unmendable(&UploadError::Verify(VerifyError::Sink(
        SinkError::Exists { key: "k".into() }
    ))));
    assert!(!unmendable(&UploadError::Io(std::io::Error::other("x"))));
    let source = std::io::Error::other("x");
    assert!(!unmendable(&UploadError::Unreadable { file, source }));
    assert!(!unmendable(&UploadError::Verify(VerifyError::Sink(
        SinkError::Transient { reason: "x".into() }
    ))));
    assert!(!unmendable(&UploadError::Verify(VerifyError::Sink(
        SinkError::ChecksumMissing { key: "k".into() }
    ))));
}

/// Steps in order, each with the `failing_since` its `progress` then reports; then `Held` for good.
struct Script(VecDeque<(Step, Option<Duration>)>, Option<Duration>);

impl BackupDriver for Script {
    fn probe<'a>(
        &'a mut self,
        _random: &'a mut (dyn FnMut() -> u64 + Send),
    ) -> kvik_backup::DriverFuture<'a, Result<(), Refused>> {
        Box::pin(async { Ok(()) })
    }
    fn step<'a>(&'a mut self, _now: Duration) -> kvik_backup::DriverFuture<'a, Step> {
        let s = match self.0.pop_front() {
            Some((s, f)) => {
                self.1 = f;
                s
            }
            None => Step::Held,
        };
        Box::pin(async move { s })
    }
    fn progress(&self) -> Progress {
        Progress {
            failing_since: self.1,
            ..Progress::default()
        }
    }
}

fn too_large() -> UploadError {
    UploadError::TooLarge {
        file: FileRef {
            kind: kind::COMPACTED,
            file_id: 1,
        },
        size: 9,
    }
}

#[test]
fn a_progress_step_leaves_an_at_once_stall_and_its_start_as_they_are() {
    let (run, shared, stop, bell) = run_with();
    let five = Duration::from_secs(5);
    let d = Script(
        VecDeque::from([
            (Step::Failed(too_large()), Some(five)),
            (Step::Progress, None),
            (Step::Failed(too_large()), Some(Duration::from_secs(7))),
            (Step::Progress, None),
        ]),
        None,
    );
    let t = std::thread::spawn(move || run.go(Box::new(d)));
    until("the script never ran", || lock(&shared).steps >= 5);
    stop.store(true, Ordering::SeqCst);
    bell.ring();
    t.join().unwrap();
    let s = lock(&shared);
    assert!(s.stuck.is_some());
    assert_eq!(s.progress.failing_since, Some(five));
}

#[test]
fn an_idle_step_ends_an_at_once_stall_and_its_start() {
    let (run, shared, stop, bell) = run_with();
    let d = Script(
        VecDeque::from([
            (Step::Failed(too_large()), Some(Duration::from_secs(5))),
            (Step::Progress, None),
            (Step::Idle, None),
        ]),
        None,
    );
    let t = std::thread::spawn(move || run.go(Box::new(d)));
    until("the script never ran", || lock(&shared).steps >= 4);
    stop.store(true, Ordering::SeqCst);
    bell.ring();
    t.join().unwrap();
    let s = lock(&shared);
    assert_eq!(s.stuck, None);
    assert_eq!(s.progress.failing_since, None);
}

/// Q-13167: only a step counts, never the wait after one.
#[test]
fn a_thread_that_waits_between_steps_or_has_ended_never_stalls() {
    let hour = Duration::from_secs(3_600);
    let error = SinkError::Transient { reason: "x".into() };
    for step in [Step::Idle, Step::Held, Step::Retry { after: hour, error }] {
        let (mut run, shared, stop, bell) = run_with();
        run.tuning.idle_poll = hour;
        let clock = crate::env::ManualClock::new(Timestamp(0));
        run.clock = Arc::new(clock.clone());
        let d = Script(VecDeque::from([(step, None)]), None);
        let t = std::thread::spawn(move || run.go(Box::new(d)));
        until("the script never ran", || lock(&shared).steps == 1);
        clock.advance(hour * 100);
        let now = mono(&clock);
        assert_eq!(stalled(&lock(&shared), now, hour), None);
        stop.store(true, Ordering::SeqCst);
        bell.ring();
        t.join().unwrap();
        assert_eq!(stalled(&lock(&shared), now, hour), None);
    }
}

fn stalled_since(s: &Store) -> Timestamp {
    match backup_reason(s) {
        Some(Reason::BackupStalled { since, .. }) => since,
        other => panic!("not stalled: {other:?}"),
    }
}

fn len(r: &Rig, p: &Path) -> u64 {
    r.fs.open(p, OpenMode::ReadWrite).unwrap().len().unwrap()
}

fn largest_sealed_segment(r: &Rig, s: &Store) -> u64 {
    let c = catalogue(s);
    segments(&c)
        .iter()
        .map(|e| len(r, &segment_path(&e.description)))
        .max()
        .unwrap_or(0)
}

fn largest_live_compacted(r: &Rig, s: &Store) -> u64 {
    let c = catalogue(s);
    c.live()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .map(|e| {
            let d = &e.description;
            let name = kvik_files::name::compacted(d.generation, d.file_id);
            len(
                r,
                &Path::new(SRC).join(kvik_files::name::DATA_DIR).join(name),
            )
        })
        .max()
        .unwrap_or(0)
}

fn largest_record(r: &Rig) -> u64 {
    let dir = Path::new(SRC);
    let id = kvik_log::store::read_descriptor(&r.fs, dir)
        .unwrap()
        .store_id;
    let f = r.fs.open(&dir.join("MANIFEST"), OpenMode::Read).unwrap();
    let mut b = vec![0u8; usize::try_from(f.len().unwrap()).unwrap()];
    f.read_at(&mut b, 0).unwrap();
    kvik_files::image::read(&b, &id)
        .unwrap()
        .records()
        .map(|rec| rec.encode().unwrap().len() as u64 + 8)
        .max()
        .unwrap_or(0)
}

/// Q-11552 at store level: log segments sealed after a too-large compacted file still go up, and the stall reads
/// the same, with the same start, all the while. Few input segments keep the publish record below the limit.
#[test]
fn a_too_large_compacted_file_holds_its_stall_while_later_segments_go_up() {
    let r = Rig::new();
    let s = open_with(&r, compaction_on);
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    // One batch a segment: the log seals on real time, so facts emitted one by one spread over as many segments as the
    // host is slow, and the publish record that lists them all then outgrows the compacted file.
    for segment in 0..64i64 {
        let facts: Vec<Reading> = (32 * segment..32 * (segment + 1))
            .map(|i| {
                // Values that do not compress, so the compacted file outgrows every segment and record.
                let x = (i as u64 + 1)
                    .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                    .rotate_left(29);
                let t = Timestamp(1_767_225_600_000_000_000 + i * 1_000_000_000);
                Reading::new(a, t, Value::F64((x >> 11) as f64))
            })
            .collect();
        block_on(s.emit(&facts)).unwrap();
        r.seal(&s, SRC);
    }
    // Sealed at every tick, so no segment gathers much of what the ticks write; envelope room on each segment and
    // record, and a compacted file whose own object is above that.
    let mut max = 0;
    until("no compacted file outgrew every segment and record", || {
        r.clock.advance(Duration::from_secs(30));
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
        r.seal(&s, SRC);
        max = largest_sealed_segment(&r, &s).max(largest_record(&r)) + 128;
        largest_live_compacted(&r, &s) > max
    });
    lock(&w(&s).backup.tuning).max_object = max;
    attach(&s, Arc::new(MemSink::new())).unwrap();
    until("never stalled", || backup_reason(&s).is_some());
    let since = stalled_since(&s);
    for round in 0..3i64 {
        r.clock.advance(Duration::from_secs(60));
        emit(&s, a, 1_000 + round, 1.0);
        r.seal(&s, SRC);
        let sealed = segments(&catalogue(&s)).len();
        until("a later segment never went up", || {
            assert_eq!(stalled_since(&s), since);
            let c = catalogue(&s);
            let up = segments(&c)
                .iter()
                .filter(|e| e.verified.contains(&Tier::Deep))
                .count();
            up == sealed
        });
    }
    assert_eq!(stalled_since(&s), since);
    shut(s);
}
