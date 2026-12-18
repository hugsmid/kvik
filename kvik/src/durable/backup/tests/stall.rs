//! When an at-once stall ends (Q-11552): only a step that finds nothing to do.

use std::collections::VecDeque;

use super::*;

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

fn largest_compacted(r: &Rig) -> u64 {
    let dir = Path::new(SRC).join("data");
    r.fs.paths()
        .into_iter()
        .filter(|p| p.starts_with(&dir))
        .map(|p| len(r, &p))
        .max()
        .unwrap_or(0)
}

fn stalled_since(s: &Store) -> Timestamp {
    match backup_reason(s) {
        Some(Reason::BackupStalled { since, .. }) => since,
        other => panic!("not stalled: {other:?}"),
    }
}

/// Q-11552 at store level: log segments sealed after a too-large compacted file still go up, and the stall reads
/// the same, with the same start, all the while.
#[test]
fn a_too_large_compacted_file_holds_its_stall_while_later_segments_go_up() {
    let r = Rig::new();
    let s = open_with(&r, compaction_on);
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    for i in 0..256 {
        emit(&s, a, i, (i as f64 * 0.618_034).sin() * 1e9);
        if i % 4 == 3 {
            r.seal(&s, SRC);
        }
    }
    until_published(&r, &s, 0);
    let (seg, compacted) = (largest_sealed_segment(&r, &s), largest_compacted(&r));
    assert!(
        seg + 256 < compacted,
        "segment {seg}, compacted {compacted}"
    );
    lock(&w(&s).backup.tuning).max_object = compacted - 1;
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
