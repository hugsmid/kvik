//! A start whose reset gave the mark a new stamp copies the series directory it kept under that stamp before the open
//! returns (`format.md` A.18 Cadence, Q-12707).

mod dirs_rig;

use std::path::Path;
use std::sync::Condvar;
use std::sync::atomic::{AtomicBool, Ordering};

use dirs_rig::*;
use kvik_log::fs::{DirEntry, FaultOp, FsFile, OpenMode, Space};
use kvik_log::mark::ResetStamp;
use kvik_log::writer::{Log, SystemClock};

const STAMP: ResetStamp = ResetStamp {
    sequence: 9_000,
    nonce: 3,
};

/// Gives no entries: a copy does not ask for any.
#[derive(Debug, Default)]
struct Silent {
    void: AtomicBool,
    panics: AtomicBool,
}

impl SealHook for Silent {
    fn series(&self, _: Position, _: i64) -> Option<SeriesEntries> {
        None
    }
    fn series_void(&self) -> bool {
        assert!(!self.panics.load(Ordering::SeqCst), "a panicking hook");
        self.void.load(Ordering::SeqCst)
    }
}

/// Files whose newest series directory lies below the synced mark, with what a start under a reset is told.
fn before_the_reset() -> (Rig, DirectoryStart, Position) {
    let mut r = Rig::new(cfg());
    ingest(&mut r, 400, 0);
    r.settle();
    let w = r.w.as_ref().unwrap();
    let synced = w.stats().mark_synced;
    let mut start = w.directory_start();
    start.stamp = Some(STAMP);
    start.reset_after = Some(synced);
    (r, start, synced)
}

fn directories(fs: &MemFs, start: &DirectoryStart, hook: Option<Arc<dyn SealHook>>) -> Directories {
    let opts = DirectoryOptions {
        hook,
        status_interval: None,
    };
    Directories::new(Arc::new(fs.clone()), &dir(), STORE_ID, start.clone(), opts)
}

fn newest(fs: &MemFs) -> (Frame, SeriesDirectory) {
    read_latest(fs, &dir(), Family::Series, |b| {
        SeriesDirectory::decode(b, &STORE_ID)
    })
    .unwrap()
    .unwrap()
}

#[test]
fn the_first_step_copies_the_kept_directory_under_the_new_stamp_with_its_write_time() {
    let (r, start, synced) = before_the_reset();
    let (frame, kept) = newest(&r.fs);
    assert!(kept.through.sequence > 0 && kept.stamp != start.stamp);
    let mut d = directories(&r.fs, &start, Some(Arc::new(Silent::default())));
    let (now, wall) = (r.clock.monotonic(), r.clock.wall() + 3_600_000_000_000);
    d.run(synced, now, wall);
    assert!(!d.started());
    let (copy, content) = newest(&r.fs);
    // A reader judges the candidates at the write time: a later one would let a fact ahead of it go unseen.
    assert_eq!(copy.written_at, frame.written_at);
    assert_eq!(
        (copy.generation, copy.file_id),
        (frame.generation, frame.file_id + 1)
    );
    assert_eq!(
        content,
        SeriesDirectory {
            stamp: Some(STAMP),
            ..kept
        }
    );
    for _ in 0..1_000 {
        d.run(synced, now, wall);
    }
    assert!(d.started());
    assert_eq!(newest(&r.fs).0.file_id, copy.file_id, "copied once");
}

#[test]
fn nothing_is_copied_under_an_unchanged_stamp_without_a_hook_or_once_the_directories_are_void() {
    let (r, start, synced) = before_the_reset();
    let same = DirectoryStart {
        stamp: newest(&r.fs).1.stamp,
        ..start.clone()
    };
    let void = Silent::default();
    void.void.store(true, Ordering::SeqCst);
    type Case<'a> = (&'a str, &'a DirectoryStart, Option<Arc<dyn SealHook>>);
    let cases: [Case; 3] = [
        ("unchanged", &same, Some(Arc::new(Silent::default()))),
        ("no hook", &start, None),
        ("void", &start, Some(Arc::new(void))),
    ];
    for (what, start, hook) in cases {
        let fs = r.fs.snapshot();
        let before = newest(&fs);
        let mut d = directories(&fs, start, hook);
        d.run(synced, r.clock.monotonic(), r.clock.wall());
        assert_eq!(newest(&fs), before, "{what}");
    }
}

#[test]
fn a_kept_directory_is_not_copied_once_the_directories_were_void() {
    let (r, start, synced) = before_the_reset();
    let (now, wall) = (r.clock.monotonic(), r.clock.wall());
    for (what, void) in [("void", true), ("a panic", false)] {
        let fs = r.fs.snapshot();
        let before = newest(&fs);
        let hook = Arc::new(Silent::default());
        hook.void.store(void, Ordering::SeqCst);
        hook.panics.store(!void, Ordering::SeqCst);
        let mut d = directories(&fs, &start, Some(hook.clone()));
        d.run(synced, now, wall);
        assert_eq!(newest(&fs), before, "{what}");
        hook.void.store(false, Ordering::SeqCst);
        hook.panics.store(false, Ordering::SeqCst);
        d.run(synced, now, wall);
        assert!(!d.started());
        assert_eq!(newest(&fs) == before, void, "{what}");
    }
}

#[test]
fn a_copy_that_fails_is_tried_again_and_holds_nothing_back() {
    let (r, start, synced) = before_the_reset();
    let before = newest(&r.fs);
    let mut d = directories(&r.fs, &start, Some(Arc::new(Silent::default())));
    let mut now = r.clock.monotonic();
    let wall = r.clock.wall();
    for _ in 0..2 {
        r.fs.fail_nth(FaultOp::Rename, "derived/", 0, std::io::ErrorKind::Other);
        d.run(synced, now, wall);
        assert_eq!(newest(&r.fs), before);
        assert_eq!(
            d.run(synced, now, wall),
            Some(Duration::ZERO),
            "the start goes on"
        );
        now += Duration::from_secs(1);
    }
    r.fs.set_free_space(0);
    for _ in 0..1_000 {
        d.run(synced, now, wall);
    }
    assert!(d.started());
    assert_eq!(newest(&r.fs), before);
    r.fs.set_free_space(u64::MAX);
    let until = now + Duration::from_secs(2);
    while newest(&r.fs) == before {
        let wait = d.run(synced, now, wall).expect("due again");
        assert!(!wait.is_zero() || newest(&r.fs) != before);
        now += wait;
        assert!(now < until, "tried again after its wait");
    }
    assert_eq!(newest(&r.fs).1.stamp, start.stamp);
}

#[test]
fn a_directory_kept_under_the_stamp_before_sets_the_position_bound_by_its_entries() {
    let (r, start, _) = before_the_reset();
    let kept = newest(&r.fs).1;
    let by_entries = 16 * kept.entries.len() as u64;
    assert!(by_entries > 1);
    for least in [1, by_entries + 1] {
        let fs = r.fs.snapshot();
        let start = DirectoryStart {
            series_positions: least,
            ..start.clone()
        };
        let mut d = directories(&fs, &start, Some(Arc::new(Silent::default())));
        let due = Some(kept.through.sequence + least.max(by_entries));
        let (now, wall) = (r.clock.monotonic(), r.clock.wall());
        fs.fail_nth(FaultOp::Rename, "derived/", 0, std::io::ErrorKind::Other);
        d.run(kept.through, now, wall);
        assert_eq!(newest(&fs).1.stamp, kept.stamp);
        assert_eq!(d.series_due_at(), due, "kept, at least {least}");
        d.run(kept.through, now + Duration::from_secs(1), wall);
        assert_eq!(newest(&fs).1.stamp, start.stamp);
        assert_eq!(d.series_due_at(), due, "copied, at least {least}");
    }
}

#[test]
fn a_copy_that_failed_is_tried_again_before_a_start_that_backs_off() {
    let (r, start, synced) = before_the_reset();
    let before = newest(&r.fs);
    for _ in 0..8 {
        let kind = std::io::ErrorKind::PermissionDenied;
        r.fs.fail_nth(FaultOp::ReadDir, "store/log", 0, kind);
    }
    // While the hook panics no copy is tried, so the start's wait grows and the copy's does not.
    let hook = Arc::new(Silent::default());
    hook.panics.store(true, Ordering::SeqCst);
    let mut d = directories(&r.fs, &start, Some(hook.clone()));
    let (mut now, wall) = (r.clock.monotonic(), r.clock.wall());
    let mut wait = Duration::ZERO;
    while wait < Duration::from_secs(5) {
        now += wait;
        wait = d.run(synced, now, wall).unwrap();
        assert!(!d.started());
    }
    hook.panics.store(false, Ordering::SeqCst);
    r.fs.fail_nth(FaultOp::Rename, "derived/", 0, std::io::ErrorKind::Other);
    assert_eq!(d.run(synced, now, wall), Some(100 * MS), "the copy's wait");
    assert_eq!(newest(&r.fs), before);
    d.run(synced, now + 100 * MS, wall);
    assert!(!d.started());
    assert_eq!(newest(&r.fs).1.stamp, start.stamp);
}

#[test]
fn a_shutdown_inside_the_wait_of_a_failed_copy_leaves_a_directory_of_the_new_stamp() {
    let (r, start, synced) = before_the_reset();
    let kept = newest(&r.fs).1;
    for (what, fails, after) in [
        ("inside the wait", true, 50 * MS),
        ("after the wait", true, 150 * MS),
        ("copied", false, 50 * MS),
    ] {
        let fs = r.fs.snapshot();
        let mut d = directories(&fs, &start, Some(r.hook.clone()));
        let (now, wall) = (r.clock.monotonic(), r.clock.wall());
        if fails {
            fs.fail_nth(FaultOp::Rename, "derived/", 0, std::io::ErrorKind::Other);
        }
        d.run(synced, now, wall);
        assert_eq!(newest(&fs).1.stamp == start.stamp, !fails, "{what}");
        d.finish(synced, now + after, wall);
        assert!(!d.started(), "{what}");
        let left = newest(&fs).1;
        assert_eq!(left.stamp, start.stamp, "{what}");
        assert!(left.through >= kept.through, "{what}");
    }
}

/// A kill or a power loss at each step leaves a directory of the old stamp or of the new one, and the copy only ever
/// says what the kept one said; the next start, under the same stamp or one reset later, seeds from one of them.
#[test]
fn a_store_killed_at_any_step_of_the_copy_keeps_a_directory_with_the_kept_content() {
    let (r, start, synced) = before_the_reset();
    let kept = newest(&r.fs).1;
    let again = DirectoryStart {
        stamp: Some(ResetStamp {
            sequence: 9_001,
            nonce: 4,
        }),
        prior_stamp: start.stamp,
        ..start.clone()
    };
    let run = |fs: &MemFs| {
        directories(fs, &start, Some(Arc::new(Silent::default()))).run(
            synced,
            r.clock.monotonic(),
            r.clock.wall(),
        )
    };
    let ops = {
        let fs = r.fs.snapshot();
        fs.clear_ops();
        run(&fs);
        fs.ops().len()
    };
    assert!(ops >= 3, "a creation, a write and a rename: {ops}");
    let mut copied = 0;
    for n in 0..=ops {
        for power in [false, true] {
            let fs = r.fs.snapshot();
            fs.crash_after(n);
            run(&fs);
            if power {
                fs.power_loss_partial(n as u64);
            } else {
                fs.restart();
            }
            for (_, p) in directory::generations(&fs, &dir(), Family::Series) {
                let Ok((_, d)) = SeriesDirectory::decode(&fs.read(&p).unwrap(), &STORE_ID) else {
                    assert!(power, "n {n}: only a power loss tears a file");
                    continue;
                };
                if d.stamp == start.stamp {
                    copied += 1;
                    let stamp = kept.stamp;
                    assert_eq!(SeriesDirectory { stamp, ..d }, kept, "n {n}, power {power}");
                }
            }
            if !power {
                let same = kept_series(&fs, &dir(), &STORE_ID, &start);
                assert_eq!(same.unwrap().1.through, kept.through, "n {n}");
                let later = kept_series(&fs, &dir(), &STORE_ID, &again);
                assert_eq!(later.is_some(), newest(&fs).1.stamp == start.stamp, "n {n}");
            }
        }
    }
    assert!(copied > 0);
}

#[test]
fn the_first_step_run_ahead_of_the_others_is_not_run_again() {
    let (r, start, synced) = before_the_reset();
    let mut d = directories(&r.fs, &start, Some(Arc::new(Silent::default())));
    assert_eq!(d.series_due_at(), None);
    d.finish(synced, r.clock.monotonic(), r.clock.wall());
    assert!(!d.started() && d.series_due_at().is_some());
}

/// Holds `kvik-maint` at its next call of the file system while shut.
#[derive(Clone, Debug)]
struct Gate(MemFs, Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    fn shut(fs: &MemFs) -> Gate {
        Gate(fs.clone(), Arc::new((Mutex::new(true), Condvar::new())))
    }
    fn open_now(&self) {
        *self.1.0.lock().unwrap() = false;
        self.1.1.notify_all();
    }
    fn fs(&self) -> &MemFs {
        if std::thread::current().name() == Some("kvik-maint") {
            let shut = self.1.0.lock().unwrap();
            drop(self.1.1.wait_while(shut, |shut| *shut).unwrap());
        }
        &self.0
    }
}

impl Fs for Gate {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        self.fs().open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.fs().create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        self.fs().read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.fs().rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.fs().remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.fs().sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<Space> {
        self.fs().space(path)
    }
}

/// The writer of the store in `fs` after a kill, started in the boot `boot`.
fn recovered(fs: Arc<dyn Fs>, boot: u8) -> LogWriter {
    let store = StoreDir::open(fs, &dir(), None).unwrap();
    LogWriter::open(store, cfg(), Some([boot; 16]), Duration::ZERO, T0).unwrap()
}

fn started(w: LogWriter) -> Log {
    let opts = DirectoryOptions {
        hook: Some(Arc::new(Silent::default())),
        status_interval: None,
    };
    Log::start_with(w, Arc::new(SystemClock::default()), Some(opts)).unwrap()
}

#[test]
fn the_copy_is_on_disk_when_the_start_returns_with_the_maintenance_thread_held() {
    let fs = before_the_reset().0.fs.snapshot();
    let kept = newest(&fs).1;
    let gate = Gate::shut(&fs);
    let w = recovered(Arc::new(gate.clone()), 2);
    assert!(w.start_report().entry.is_some());
    let stamp = w.directory_start().stamp;
    let log = started(w);
    let at_return = newest(&fs).1;
    // Before any assertion: a failure while the gate is shut would wait for the thread for ever.
    gate.open_now();
    let stopped = log.shutdown();
    assert!(stamp.is_some() && stamp != kept.stamp);
    assert_eq!(at_return, SeriesDirectory { stamp, ..kept });
    stopped.unwrap();
}

#[test]
fn a_start_halted_after_its_recovery_entry_changes_no_derived_file() {
    let fs = before_the_reset().0.fs.snapshot();
    // One start under a reset first: a halted start has no stamp, and a directory of none would not be copied.
    started(recovered(Arc::new(fs.clone()), 2))
        .shutdown()
        .unwrap();
    assert!(newest(&fs).1.stamp.is_some());
    fs.fail_nth(FaultOp::Sync, "log/MARK", 0, std::io::ErrorKind::Other);
    let w = recovered(Arc::new(fs.clone()), 3);
    assert!(w.fault().is_some() && w.start_report().entry.is_some());
    assert!(w.directory_start().reset_after.is_some());
    let derived = || {
        let paths = fs.paths().into_iter();
        let of = paths.filter(|p| p.starts_with(dir().join(DERIVED_DIR)));
        of.map(|p| (fs.read(&p).unwrap(), p)).collect::<Vec<_>>()
    };
    let before = derived();
    let log = started(w);
    assert!(derived() == before, "at the start");
    let _ = log.shutdown();
    assert!(derived() == before, "after the shutdown");
}
