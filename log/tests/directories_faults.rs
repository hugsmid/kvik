//! Derived files under losses recorded after they were written and under failures that back off (`format.md` A.18).
mod dirs_rig;

use dirs_rig::*;
use kvik_log::directory::status::stop;
use kvik_log::manifest::{LossCause, LostRange, RECORD_LOST_RANGE};
use kvik_log::writer::{Fault, FaultOp, Log, Stopper, SystemClock};
use std::sync::OnceLock;

fn loss(identity: u64, first: u64, last: u64, extends: bool) -> LostRange {
    LostRange {
        positions: None,
        identity: (0, identity),
        first: (0, first),
        last: (0, last),
        file_id: 1,
        offset: 0,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends,
        stamp: None,
    }
}

fn record_loss(r: &Rig, l: &LostRange) {
    let path = dir().join("MANIFEST");
    let mut bytes = r.fs.read(&path).unwrap();
    let m = read_manifest(&bytes, &STORE_ID).unwrap();
    bytes.truncate(m.valid_end as usize);
    bytes.extend_from_slice(&encode_record(
        RECORD_LOST_RANGE,
        m.last_epoch() + 1,
        0,
        T0,
        Some(l),
    ));
    rewrite(r, &path, &bytes);
}

#[test]
fn a_loss_extended_under_its_identity_below_the_series_directory_drops_it() {
    let mut r = Rig::new(cfg());
    ingest(&mut r, 300, 0);
    r.settle();
    let (f, s) = r.series().unwrap();
    let start = r.w.as_ref().unwrap().directory_start();
    let at = s.through.sequence - 3;
    record_loss(&r, &loss(at, at, at, false));
    assert!(
        kept_series(&r.fs, &dir(), &STORE_ID, &start).is_none_or(|(_, k)| k.through.sequence < at)
    );
    // Written with that loss known: one position lost at or below `through`.
    let known = SeriesDirectory {
        lost: 1,
        ..s.clone()
    };
    let frame = Frame {
        file_id: f.file_id + 1,
        ..f
    };
    directory::write_file(
        &r.fs,
        &dir(),
        Family::Series,
        frame.file_id,
        &known.encode(frame, STORE_ID).unwrap(),
    )
    .unwrap();
    let kept = kept_series(&r.fs, &dir(), &STORE_ID, &start).expect("kept with the loss known");
    assert_eq!(kept.1.through, s.through);
    // The loss grows downward by twenty positions under the same identity.
    record_loss(&r, &loss(at, at - 20, at, true));
    let kept = kept_series(&r.fs, &dir(), &STORE_ID, &start);
    assert!(
        kept.as_ref()
            .is_none_or(|(_, k)| k.through.sequence < at - 20),
        "kept through {:?} although positions {}..={} below it are now lost",
        kept.map(|k| k.1.through.sequence),
        at - 20,
        at
    );
}

#[test]
fn a_loss_that_grows_only_above_the_series_directory_keeps_it() {
    let mut r = Rig::new(cfg());
    ingest(&mut r, 300, 0);
    r.settle();
    let (f, s) = r.series().unwrap();
    let start = r.w.as_ref().unwrap().directory_start();
    let at = s.through.sequence;
    record_loss(&r, &loss(at, at, at, false));
    let known = SeriesDirectory {
        lost: 1,
        ..s.clone()
    };
    let frame = Frame {
        file_id: f.file_id + 1,
        ..f
    };
    directory::write_file(
        &r.fs,
        &dir(),
        Family::Series,
        frame.file_id,
        &known.encode(frame, STORE_ID).unwrap(),
    )
    .unwrap();
    record_loss(&r, &loss(at, at, at + 50, true));
    let kept =
        kept_series(&r.fs, &dir(), &STORE_ID, &start).expect("no position below it is newly lost");
    assert_eq!(kept.1.through, s.through);
}

struct NoSeries;

impl SealHook for NoSeries {
    fn series(&self, _: Position, _: i64) -> Option<SeriesEntries> {
        None
    }
    fn status(&self) -> Option<StatusContent> {
        Some(StatusContent {
            health: 0,
            partial: false,
            pressure: false,
            reasons: Vec::new(),
            counters: Vec::new(),
            slot_count: 0,
        })
    }
}

#[test]
fn a_series_hook_that_keeps_failing_does_not_starve_the_status_file() {
    let mut r = Rig::new(cfg());
    ingest(&mut r, 300, 0);
    r.settle();
    let synced = r.w.as_ref().unwrap().stats().mark_synced;
    let mut start = r.w.as_ref().unwrap().directory_start();
    start.series_bytes = 1;
    for p in r.derived() {
        r.fs.remove_file(&p).unwrap();
    }
    let mut d = Directories::new(
        Arc::new(r.fs.clone()),
        &dir(),
        STORE_ID,
        start,
        DirectoryOptions {
            hook: Some(Arc::new(NoSeries)),
            status_interval: Some(Duration::from_secs(60)),
        },
    );
    let status = |r: &Rig| {
        read_latest(&r.fs, &dir(), Family::Status, |b| {
            StatusFile::decode(b, &STORE_ID)
        })
        .unwrap()
        .map(|(f, _)| f.file_id)
    };
    let begin = Duration::from_secs(1_000);
    let (mut now, mut wall) = (begin, T0);
    let mut last = None;
    let mut writes = 0;
    // The maintenance thread's loop: run, then wait as long as asked, at most a second.
    while now <= begin + Duration::from_secs(600) {
        let after = d.run(synced, now, wall).unwrap_or(Duration::from_secs(1));
        let s = status(&r);
        if s != last {
            writes += 1;
            last = s;
        }
        let step = after.clamp(Duration::from_millis(1), Duration::from_secs(1));
        now += step;
        wall += i64::try_from(step.as_nanos()).unwrap();
    }
    assert!(
        writes >= 9,
        "the status file was written {writes} times in 600 s at a 60 s interval"
    );
    assert!(r.load().is_some(), "the root is written all the same");
}

#[derive(Debug)]
struct NoDerived(MemFs);

impl Fs for NoDerived {
    fn open(
        &self,
        path: &std::path::Path,
        mode: kvik_log::fs::OpenMode,
    ) -> std::io::Result<Box<dyn kvik_log::fs::FsFile>> {
        self.0.open(path, mode)
    }
    fn create_dir_all(&self, path: &std::path::Path) -> std::io::Result<()> {
        self.0.create_dir_all(path)
    }
    fn read_dir(&self, path: &std::path::Path) -> std::io::Result<Vec<kvik_log::fs::DirEntry>> {
        if path.ends_with(DERIVED_DIR) {
            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        }
        self.0.read_dir(path)
    }
    fn rename(&self, from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
        self.0.rename(from, to)
    }
    fn remove_file(&self, path: &std::path::Path) -> std::io::Result<()> {
        self.0.remove_file(path)
    }
    fn sync_dir(&self, path: &std::path::Path) -> std::io::Result<()> {
        self.0.sync_dir(path)
    }
    fn space(&self, path: &std::path::Path) -> std::io::Result<kvik_log::fs::Space> {
        self.0.space(path)
    }
}

#[test]
fn a_start_that_backs_off_asks_to_run_again_after_its_wait() {
    let mut r = Rig::new(cfg());
    ingest(&mut r, 100, 0);
    r.settle();
    let synced = r.w.as_ref().unwrap().stats().mark_synced;
    let start = r.w.as_ref().unwrap().directory_start();
    let mut d = Directories::new(
        Arc::new(NoDerived(r.fs.clone())),
        &dir(),
        STORE_ID,
        start,
        DirectoryOptions::default(),
    );
    let now = Duration::from_secs(1_000);
    let asked: Vec<_> = (0..1_000).map(|_| d.run(synced, now, T0)).collect();
    let at_once = asked.iter().filter(|a| **a == Some(Duration::ZERO)).count();
    assert!(
        at_once <= 1,
        "{at_once} of 1000 runs at one instant ask to run again at once"
    );
    assert_eq!(d.stats().failed, 1, "tried once while it backs off");
    assert!(
        asked[1..]
            .iter()
            .all(|a| a.is_some_and(|w| w <= Duration::from_millis(100)))
    );
    let later = now + Duration::from_millis(100);
    assert!(
        d.run(synced, later, T0)
            .is_some_and(|w| w == Duration::from_millis(200))
    );
    assert_eq!(d.stats().failed, 2, "tried again once the wait is over");
}

/// A healthy hook that gives a read-only store's last content once the log has halted.
struct Ending;

impl SealHook for Ending {
    fn series(&self, _: Position, _: i64) -> Option<SeriesEntries> {
        None
    }
    fn status(&self) -> Option<StatusContent> {
        Some(StatusContent::default())
    }
    fn last_status(&self, halted: bool) -> Option<StatusContent> {
        halted.then(|| StatusContent {
            health: health::READ_ONLY,
            reasons: vec![7],
            ..StatusContent::default()
        })
    }
}

fn writer(fs: &MemFs) -> LogWriter {
    let new = NewStore {
        store_id: STORE_ID,
        created_at: T0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "kvik test".into(),
    };
    let store = StoreDir::open(Arc::new(fs.clone()), &dir(), Some(&new)).unwrap();
    LogWriter::open(store, cfg(), Some([1; 16]), Duration::ZERO, T0).unwrap()
}

fn run(w: LogWriter) -> Log {
    let opts = DirectoryOptions {
        hook: Some(Arc::new(Ending)),
        status_interval: Some(Duration::from_secs(60)),
    };
    Log::start_with(w, Arc::new(SystemClock::default()), Some(opts)).unwrap()
}

fn fault() -> Fault {
    Fault {
        op: FaultOp::Stopped,
        path: dir(),
        kind: std::io::ErrorKind::Other,
        message: "stopped".into(),
    }
}

fn status_of(fs: &MemFs) -> Option<(u64, StatusFile)> {
    read_latest(fs, &dir(), Family::Status, |b| {
        StatusFile::decode(b, &STORE_ID)
    })
    .unwrap()
    .map(|(f, s)| (f.file_id, s))
}

fn until(what: &str, f: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !f() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        std::thread::sleep(MS);
    }
}

fn ended(fs: &MemFs) -> bool {
    status_of(fs).is_some_and(|(_, s)| s.health == health::READ_ONLY)
}

/// `spec.md` §3 Write or sync failure, Q-13673.
#[test]
fn a_halted_writer_writes_one_last_status_file_and_no_other() {
    let fs = MemFs::new();
    let log = run(writer(&fs));
    until("no status file", || status_of(&fs).is_some());
    let (before, healthy) = status_of(&fs).unwrap();
    assert_eq!(healthy.health, health::OK);
    log.stopper().stop_writes(fault());
    until("no last status file", || ended(&fs));
    let (id, last) = status_of(&fs).unwrap();
    assert!(id > before);
    assert_eq!((last.reasons, last.pressure), (vec![7], false));
    assert_eq!((healthy.stop, last.stop), (stop::RUNNING, stop::RUNNING));
    // The generation before is removed after the rename that shows the file.
    until("the older file stays", || {
        directory::generations(&fs, &dir(), Family::Status).len() == 1
    });
    let ops = fs.ops().len();
    std::thread::sleep(Duration::from_millis(1_500));
    assert!(log.shutdown().is_err());
    assert_eq!(fs.ops().len(), ops, "{:?}", &fs.ops()[ops..]);
}

#[test]
fn the_last_status_file_is_tried_again_until_the_disk_takes_it() {
    let fs = MemFs::new();
    let log = run(writer(&fs));
    until("no status file", || status_of(&fs).is_some());
    for _ in 0..3 {
        let kind = std::io::ErrorKind::StorageFull;
        fs.fail_nth(kvik_log::fs::FaultOp::Write, "status-", 0, kind);
    }
    log.stopper().stop_writes(fault());
    until("no last status file", || ended(&fs));
    let (_, last) = status_of(&fs).unwrap();
    assert_eq!(last.counter(counter::DERIVED_FAILED), Some(3));
    assert!(log.shutdown().is_err());
}

/// The wait after a failed try does not hold up a stop, which tries once more.
#[test]
fn a_stop_tries_the_last_status_file_once_more_at_once() {
    let fs = MemFs::new();
    let w = writer(&fs);
    w.halt().set(fault());
    fs.set_free_space(0);
    let log = run(w);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!ended(&fs));
    fs.set_free_space(1 << 40);
    assert!(log.shutdown().is_err());
    assert!(ended(&fs));
}

#[test]
fn a_halt_before_the_starts_work_still_writes_a_file_newer_than_those_on_disk() {
    let fs = MemFs::new();
    let w = writer(&fs);
    let old = Frame {
        generation: 0,
        file_id: 7,
        written_at: T0,
    };
    let bytes = StatusFile::default().encode(old, STORE_ID).unwrap();
    directory::write_file(&fs, &dir(), Family::Status, 7, &bytes).unwrap();
    w.halt().set(fault());
    let log = run(w);
    until("no last status file", || ended(&fs));
    assert_eq!(status_of(&fs).unwrap().0, 8);
    assert!(log.shutdown().is_err());
}

/// Q-13677.
#[test]
fn a_shutdown_marks_a_clean_stop_in_one_last_file() {
    let fs = MemFs::new();
    let log = run(writer(&fs));
    until("no status file", || status_of(&fs).is_some());
    let (before, running) = status_of(&fs).unwrap();
    assert_eq!(running.stop, stop::RUNNING);
    log.shutdown().unwrap();
    let (id, last) = status_of(&fs).unwrap();
    assert!(id > before);
    assert_eq!((last.stop, last.health), (stop::CLEAN, health::OK));
    assert_eq!(directory::generations(&fs, &dir(), Family::Status).len(), 1);
}

/// The start's work may not have begun: the file still takes an id above those on disk.
#[test]
fn a_shutdown_at_once_marks_a_clean_stop_over_the_file_of_a_killed_writer() {
    for _ in 0..50 {
        let fs = MemFs::new();
        let w = writer(&fs);
        let old = Frame {
            generation: 0,
            file_id: 7,
            written_at: T0,
        };
        let killed = StatusFile {
            stop: stop::RUNNING,
            ..StatusFile::default()
        };
        let bytes = killed.encode(old, STORE_ID).unwrap();
        directory::write_file(&fs, &dir(), Family::Status, 7, &bytes).unwrap();
        run(w).shutdown().unwrap();
        let (id, last) = status_of(&fs).unwrap();
        assert!(id > 7);
        assert_eq!(last.stop, stop::CLEAN);
    }
}

#[test]
fn a_shutdown_whose_last_file_the_disk_refuses_leaves_no_mark() {
    let fs = MemFs::new();
    let log = run(writer(&fs));
    until("no status file", || status_of(&fs).is_some());
    fs.set_free_space(0);
    log.shutdown().unwrap();
    assert_eq!(status_of(&fs).unwrap().1.stop, stop::RUNNING);
}

/// Stops the store's writes from its last step, after the writer's own shutdown.
#[derive(Default)]
struct FaultsAtTheEnd(OnceLock<Stopper>);

impl SealHook for FaultsAtTheEnd {
    fn series(&self, _: Position, _: i64) -> Option<SeriesEntries> {
        None
    }
    fn status(&self) -> Option<StatusContent> {
        Ending.status()
    }
    fn last_status(&self, halted: bool) -> Option<StatusContent> {
        Ending.last_status(halted)
    }
    fn step(&self, _: Position, _: Duration, stopping: bool) -> Option<Duration> {
        if stopping {
            self.0.get().unwrap().stop_writes(fault());
        }
        None
    }
}

#[test]
fn a_fault_in_the_last_step_of_a_shutdown_leaves_a_read_only_file_and_no_mark() {
    let fs = MemFs::new();
    let hook = Arc::new(FaultsAtTheEnd::default());
    let opts = DirectoryOptions {
        hook: Some(hook.clone()),
        status_interval: Some(Duration::from_secs(60)),
    };
    let log = Log::start_with(writer(&fs), Arc::new(SystemClock::default()), Some(opts)).unwrap();
    let _ = hook.0.set(log.stopper());
    until("no status file", || status_of(&fs).is_some());
    let _ = log.shutdown();
    let (_, last) = status_of(&fs).unwrap();
    assert_eq!((last.health, last.stop), (health::READ_ONLY, stop::RUNNING));
}
