use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use super::super::directories::{
    Directories, DirectoryOptions, SealHook, SeriesEntries, StatusContent,
};
use super::super::{MarkSync, Position, WriterConfig};
use super::{Fault, Log, LogWriter, SystemClock, Watch, lock};
use crate::content::Item;
use crate::directory::status::{StatusFile, health, stop};
use crate::directory::{Family, Frame, read_latest, write_file};
use crate::facts::{FactFlags, FactRow, Quality, Value};
use crate::fs::MemFs;
use crate::store::{NewStore, StoreDir};
use std::sync::atomic::Ordering;

/// A hook whose first step once armed holds `kvik-maint` until released, then asks the log for a mark sync, as the
/// summary tree's interval checkpoint does (Q-2180). State: armed, entered, released, done.
#[derive(Debug, Default)]
struct Gate {
    watch: OnceLock<Watch>,
    state: Mutex<(bool, bool, bool, bool)>,
    cv: Condvar,
    synced: Mutex<Option<Result<Position, Fault>>>,
}

impl Gate {
    fn wait(&self, f: impl Fn(&(bool, bool, bool, bool)) -> bool) {
        let s = lock(&self.state);
        drop(
            self.cv
                .wait_while(s, |s| !f(s))
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
    fn set(&self, f: impl FnOnce(&mut (bool, bool, bool, bool))) {
        f(&mut lock(&self.state));
        self.cv.notify_all();
    }
}

impl SealHook for Gate {
    fn series(&self, _: Position, _: i64) -> Option<SeriesEntries> {
        None
    }
    fn step(&self, _: Position, _: Duration, stopping: bool) -> Option<Duration> {
        {
            let mut s = lock(&self.state);
            if stopping || !s.0 || s.1 {
                return None;
            }
            s.1 = true;
        }
        self.cv.notify_all();
        self.wait(|s| s.2);
        let r = self.watch.get().expect("watch set").sync_mark();
        *lock(&self.synced) = Some(r);
        self.set(|s| s.3 = true);
        Some(Duration::from_secs(3600))
    }
}

fn fact(t: i64) -> Item {
    Item::Fact(FactRow {
        series_id: 1,
        t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64(t as u64),
        changed_at: None,
    })
}

fn until(what: &str, f: impl Fn() -> bool) {
    let start = std::time::Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(10), "never {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_hook_step_asking_for_a_mark_sync_while_the_writer_finishes_its_seals_does_not_hang_the_shutdown()
 {
    let new = NewStore {
        store_id: [1; 16],
        created_at: 0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "test".into(),
    };
    let store = StoreDir::open(Arc::new(MemFs::new()), Path::new("s"), Some(&new)).unwrap();
    let cfg = WriterConfig {
        segment_size: 4 << 10,
        max_batch_bytes: 2 << 10,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        mark_sync: MarkSync::Interval(Duration::from_secs(3600)),
        ..WriterConfig::default()
    };
    let w = LogWriter::open(store, cfg, Some([2; 16]), Duration::ZERO, 0).unwrap();
    let gate = Arc::new(Gate::default());
    let opts = DirectoryOptions {
        hook: Some(gate.clone()),
        status_interval: None,
    };
    let log = Log::start_with(w, Arc::new(SystemClock::default()), Some(opts)).unwrap();
    gate.watch.set(log.watch()).unwrap();
    let mut t = 0;
    let write = |t: &mut i64| {
        *t += 1;
        log.submit((0..8).map(|i| fact(*t * 8 + i)).collect())
            .unwrap()
            .wait()
            .unwrap();
        assert!(*t < 1000, "no seal handed out");
    };
    while log.maint_waits().seal.is_empty() {
        write(&mut t);
    }
    until("idle after the first seal", || {
        let m = lock(&log.shared.maint);
        m.request.is_none() && m.created.is_none() && m.jobs.is_empty() && m.results.is_empty()
    });
    // A later step holds `kvik-maint`; the roll into the segment created ahead then hands it a seal it cannot start.
    gate.set(|s| s.0 = true);
    while lock(&log.shared.maint).jobs.is_empty() || !lock(&gate.state).1 {
        write(&mut t);
    }
    log.submit(vec![fact(-1)]).unwrap().wait().unwrap();
    log.submit(vec![fact(-2)]).unwrap().wait().unwrap();
    let durable = log.stats().durable;
    assert!(
        log.stats().mark_synced < durable,
        "the hook's mark sync has work to do"
    );
    let shared = log.shared.clone();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(log.shutdown()).unwrap());
    until("in the seal wait", || {
        shared.seal_wait.load(Ordering::SeqCst)
    });
    gate.set(|s| s.2 = true);
    let stopped = rx.recv_timeout(Duration::from_secs(10));
    assert!(
        matches!(stopped, Ok(Ok(()))),
        "shutdown waits on a mark sync the writer does not serve"
    );
    gate.wait(|s| s.3);
    let synced = lock(&gate.synced).take().expect("the hook asked");
    assert!(
        synced.as_ref().is_ok_and(|p| *p >= durable),
        "the mark sync a hook asks for during the seal wait is served: {synced:?}"
    );
}

struct Healthy;

impl SealHook for Healthy {
    fn series(&self, _: Position, _: i64) -> Option<SeriesEntries> {
        None
    }
    fn status(&self) -> Option<StatusContent> {
        Some(StatusContent::default())
    }
}

fn writer(fs: &MemFs) -> LogWriter {
    let new = NewStore {
        store_id: [1; 16],
        created_at: 0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "test".into(),
    };
    let store = StoreDir::open(Arc::new(fs.clone()), Path::new("s"), Some(&new)).unwrap();
    let cfg = WriterConfig::default();
    LogWriter::open(store, cfg, Some([2; 16]), Duration::ZERO, 0).unwrap()
}

fn newest(fs: &MemFs) -> Option<(Frame, StatusFile)> {
    read_latest(fs, Path::new("s"), Family::Status, |b| {
        StatusFile::decode(b, &[1; 16])
    })
    .unwrap()
}

/// Neither the start's work nor a stop has listed `derived/`, as where its listing failed.
#[test]
fn a_clean_stop_takes_an_id_above_those_on_disk_without_the_starts_work() {
    let fs = MemFs::new();
    let w = writer(&fs);
    let old = Frame {
        generation: 0,
        file_id: 7,
        written_at: 0,
    };
    let bytes = StatusFile::default().encode(old, [1; 16]).unwrap();
    write_file(&fs, Path::new("s"), Family::Status, 7, &bytes).unwrap();
    let opts = DirectoryOptions {
        hook: Some(Arc::new(Healthy)),
        ..DirectoryOptions::default()
    };
    let start = w.directory_start();
    let mut d = Directories::new(Arc::new(fs.clone()), Path::new("s"), [1; 16], start, opts);
    d.clean_stop(Position::default(), Duration::ZERO, 0);
    let (f, s) = newest(&fs).unwrap();
    assert_eq!((f.file_id, s.stop), (8, stop::CLEAN));
}

/// Read-only by a fault that its status does not show.
struct ReadOnly;

impl SealHook for ReadOnly {
    fn series(&self, _: Position, _: i64) -> Option<SeriesEntries> {
        None
    }
    fn status(&self) -> Option<StatusContent> {
        Some(StatusContent::default())
    }
    fn last_status(&self, _: bool) -> Option<StatusContent> {
        Some(StatusContent {
            health: health::READ_ONLY,
            ..StatusContent::default()
        })
    }
}

#[test]
fn no_clean_stop_replaces_the_last_file_of_a_read_only_store() {
    let fs = MemFs::new();
    let opts = DirectoryOptions {
        hook: Some(Arc::new(ReadOnly)),
        ..DirectoryOptions::default()
    };
    let log = Log::start_with(writer(&fs), Arc::new(SystemClock::default()), Some(opts)).unwrap();
    log.shutdown().unwrap();
    let (_, s) = newest(&fs).unwrap();
    assert_eq!((s.health, s.stop), (health::READ_ONLY, stop::RUNNING));
}

/// As `Log::detach` leaves it: `kvik-maint` ends before the writer's shutdown, whose outcome it cannot know (Q-13677).
#[test]
fn a_maintenance_thread_that_ends_before_the_writer_marks_no_clean_stop() {
    let fs = MemFs::new();
    let w = writer(&fs);
    let opts = DirectoryOptions {
        hook: Some(Arc::new(Healthy)),
        ..DirectoryOptions::default()
    };
    let log = Log::start_with(w, Arc::new(SystemClock::default()), Some(opts)).unwrap();
    let mark = || newest(&fs).map(|(_, s)| s.stop);
    until("a status file", || mark().is_some());
    log.shared.shut_down.store(true, Ordering::SeqCst);
    lock(&log.shared.maint).stop = true;
    log.shared.notify_maint();
    until("kvik-maint ended", || {
        log.maint.as_ref().unwrap().is_finished()
    });
    assert_eq!(mark(), Some(stop::RUNNING));
    log.shutdown().unwrap();
}
