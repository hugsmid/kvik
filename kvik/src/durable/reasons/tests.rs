//! The status file carries the reasons `Store::health` lists (`format.md` A.18), made without a wait, a write or, while
//! nothing is wrong, a read.

use std::collections::BTreeMap;
use std::time::Instant;

use kvik_log::directory::status::StatusFile;
use kvik_log::directory::{Family, read_latest};
use kvik_log::writer::{SealHook, StatusContent};

use super::*;
use crate::config::{CompactionConfig, DiskLow, LogConfig, StoreConfig, TreeConfig};
use crate::durable::wakes_tests::{Counting, Ops};
use crate::durable::{LOG_ON_ENV_CLOCK, Writer};
use crate::env::{Env, Fs, ManualClock, MemFs};
use crate::health::{
    BackupRefusal, CompactionCause, FillLevel, Health, ManifestHold, PathKind, SetAsideReport,
};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Position, Reading, SeriesId, Value};
use crate::{Span, Timestamp, Wait};

const TOTAL: u64 = 1_000_000_000;

/// The hook's reasons are the caller's, in the same order. The space a filling disk has left is not compared: the
/// status file itself may be written between the two looks.
pub(crate) fn agree(w: &Writer) {
    let but_space = |mut reasons: Vec<Reason>| {
        for r in &mut reasons {
            if let Reason::DiskFilling {
                used,
                free,
                days_left,
                ..
            } = r
            {
                (*used, *free, *days_left) = (None, 0, None);
            }
        }
        reasons
    };
    // The store's own threads may add a reason between two looks: what stands on both sides of the hook's is compared.
    let until = Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let before = but_space(listed(w));
        let kept = w.sources.kept().expect("no reasons for the status file");
        if before == but_space(listed(w)) {
            assert_eq!(but_space(kept), before);
            return;
        }
        assert!(Instant::now() < until, "the reasons never stood still");
    }
}

fn listed(w: &Writer) -> Vec<Reason> {
    match w.health() {
        Health::Ok | Health::Closed => Vec::new(),
        Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => reasons,
    }
}

struct Rig {
    clock: ManualClock,
    config: StoreConfig,
    w: Arc<Writer>,
}

fn open(name: &str, fs: Arc<dyn Fs>) -> Rig {
    open_with(name, fs, true)
}

fn open_with(name: &str, fs: Arc<dyn Fs>, compaction: bool) -> Rig {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock.clone());
    env.fs = fs;
    env.background_timers = false;
    let log = LogConfig {
        segment_size: 16 << 20,
        seal_interval: Duration::from_secs(30 * 86_400),
        // The log runs on the manual clock, which nothing moves while a commit waits.
        min_sync_interval: Duration::ZERO,
        ..LogConfig::default()
    };
    let config = StoreConfig::new(format!("durable-unit/reasons/{name}"), "Etc/UTC")
        .create_if_missing(true)
        .env(env)
        .compaction(CompactionConfig::default().enabled(compaction))
        .tree(TreeConfig::default().enabled(false))
        .limits(Limits {
            disk_low: DiskLow {
                fraction: 0.05,
                bytes: 1_000,
            },
            disk_critical: 100,
            ..Limits::default()
        })
        .log(log);
    LOG_ON_ENV_CLOCK.set(true);
    let w = Writer::open(&config);
    LOG_ON_ENV_CLOCK.set(false);
    Rig {
        clock,
        config,
        w: w.unwrap(),
    }
}

fn emit(w: &Arc<Writer>, clock: &ManualClock, v: f64) -> SeriesId {
    let spec = SeriesSpec::new(
        "a/b/c",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    );
    let id = w.define(&spec).unwrap();
    let r = Reading::new(id, clock.wall(), Value::F64(v));
    match w.emit(&[r], Intent::Normal, true).unwrap() {
        crate::durable::Emitted::Queued(q) => drop(crate::durable::tests::wait(q).unwrap()),
        crate::durable::Emitted::Ready(_) => {}
    }
    id
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn status_file(fs: &dyn Fs, w: &Writer) -> Option<StatusFile> {
    read_latest(fs, w.dir(), Family::Status, |b| {
        StatusFile::decode(b, &w.store_id())
    })
    .unwrap()
    .map(|(_, s)| s)
}

/// Every reason but a loss, with its code; a new one is met by `code`'s match, which has no wildcard.
fn table() -> Vec<(Reason, Option<u16>)> {
    let e = String::new;
    let filling = |level| Reason::DiskFilling {
        paths: vec![PathKind::Hot],
        level,
        used: None,
        free: 1,
        days_left: None,
    };
    vec![
        (Reason::IngestWaiting(Wait::QueueFull), Some(2)),
        (Reason::DiskLow { free: 1 }, Some(3)),
        (Reason::DiskCritical { free: 1 }, Some(4)),
        (Reason::SealBlocked { file_id: 1 }, Some(5)),
        (
            Reason::ManifestRebuilt {
                epoch: 1,
                provisional: false,
            },
            Some(6),
        ),
        (Reason::SegmentDamaged { file_id: 1 }, Some(7)),
        (Reason::SegmentUnreadable { file_id: 1 }, Some(8)),
        (
            Reason::StorageSuspect {
                corruptions: 3,
                within: Span::from_secs(1),
            },
            Some(9),
        ),
        (Reason::LossesUnknown { error: e() }, Some(10)),
        (
            Reason::SetAside(SetAsideReport {
                first: Position::default(),
                last: Position::default(),
                facts: 1,
                commit_time_first: Timestamp(0),
                commit_time_last: Timestamp(0),
            }),
            Some(11),
        ),
        (
            Reason::LocalDataUnreadable {
                readings: 1,
                deliveries: 0,
                evaluations: 0,
                regions: 0,
            },
            Some(12),
        ),
        (Reason::TreeBehind { cause: e() }, Some(13)),
        (
            Reason::CompactionBehind {
                lag: Duration::ZERO,
                cause: CompactionCause::Share,
            },
            Some(14),
        ),
        (filling(FillLevel::Warning), Some(15)),
        (filling(FillLevel::Notice), Some(15)),
        (
            Reason::CompactedFileDamaged {
                generation: 0,
                file_id: 1,
                error: e(),
            },
            Some(16),
        ),
        (
            Reason::BackupStalled {
                since: Timestamp(0),
                queued_files: 1,
                error: e(),
            },
            Some(17),
        ),
        (Reason::BackupRefused(BackupRefusal::NoChecksums), Some(18)),
        (
            Reason::ListingBlocked {
                file_id: 1,
                waiting: 1,
            },
            Some(19),
        ),
        (
            Reason::ManifestHeld {
                cause: ManifestHold::Corrupt,
            },
            Some(20),
        ),
        (Reason::FilesRefused { free: 1 }, Some(21)),
        (Reason::ManifestLong { bytes: 1 }, Some(22)),
        (Reason::RestoreLimitNear { bytes: 3, limit: 4 }, Some(23)),
        (Reason::StrayFile { file: e() }, Some(24)),
        (
            Reason::CursorWriteSlow {
                consumer: e(),
                waited: Duration::ZERO,
            },
            Some(25),
        ),
        (Reason::Superseded { generation: 1 }, None),
        (Reason::Other { reason: e() }, Some(0xffff)),
        (Reason::ClockSkew(SeriesId(1)), Some(0xffff)),
    ]
}

#[test]
fn each_reason_has_its_code_and_a_segment_damaged_or_unreadable_is_not_other() {
    for (r, want) in table() {
        assert_eq!(code(&r), want, "{r:?}");
        let level = match (&r, want) {
            (Reason::DiskCritical { .. } | Reason::FilesRefused { .. }, _) => health::CRITICAL,
            _ if r.needs_attention() => health::DEGRADED,
            _ => health::OK,
        };
        assert_eq!(
            status(&[r], WAIT_ATTENTION),
            (level, want.into_iter().collect())
        );
    }
    let all: Vec<Reason> = table().into_iter().rev().map(|(r, _)| r).collect();
    let (level, codes) = status(&all, Duration::ZERO);
    assert_eq!(level, health::CRITICAL);
    assert_eq!(codes, (2..=25).chain([0xffff]).collect::<Vec<u16>>());
    assert_eq!(status(&[], WAIT_ATTENTION), (health::OK, Vec::new()));
}

#[test]
fn reasons_that_are_information_leave_the_level_ok_and_are_in_the_file() {
    let quiet: Vec<Reason> = table()
        .into_iter()
        .map(|(r, _)| r)
        .filter(|r| !r.needs_attention())
        .collect();
    assert_eq!(
        status(&quiet, WAIT_ATTENTION),
        (health::OK, vec![reason::SET_ASIDE, reason::DISK_FILLING])
    );
}

/// One staged reason after another on a running store: the file on disk takes the codes `health` lists, with the
/// partial flag clear.
#[test]
fn the_status_file_carries_the_codes_of_the_reasons_health_lists() {
    let fs = MemFs::new();
    fs.set_total_space(TOTAL);
    fs.set_free_space(TOTAL / 2);
    let r = open("file", Arc::new(fs.clone()));
    let w = &r.w;
    emit(w, &r.clock, 1.0);
    type Stage<'a> = (Box<dyn Fn() + 'a>, u16);
    let stages: Vec<Stage> = vec![
        (
            Box::new(|| {
                lock(&w.counters).start_unreadable.push(3);
            }),
            reason::SEGMENT_UNREADABLE,
        ),
        (
            Box::new(|| lock(&w.counters).unchecked_readings = 1),
            reason::LOCAL_DATA_UNREADABLE,
        ),
        (
            Box::new(|| {
                w.latch.mark_damaged((0, 9), "bad".into());
            }),
            reason::COMPACTED_FILE_DAMAGED,
        ),
        (
            Box::new(|| fs.set_free_space(TOTAL / 20 * 3)),
            reason::DISK_FILLING,
        ),
    ];
    let shows = |codes: &[u16]| {
        until(&format!("the file never showed {codes:?}"), || {
            agree(w);
            r.clock.advance(STATUS_INTERVAL + Duration::from_secs(1));
            w.tick();
            std::thread::sleep(Duration::from_millis(20));
            status_file(&fs, w).is_some_and(|f| {
                assert_eq!(f.flags, 0);
                f.reasons == codes
            })
        });
        let level = u8::from(!codes.is_empty());
        assert_eq!(status(&listed(w), Duration::ZERO), (level, codes.to_vec()));
        assert_eq!(status_file(&fs, w).unwrap().health, level);
    };
    shows(&[]);
    let mut codes = Vec::new();
    for (stage, code) in stages {
        stage();
        codes.push(code);
        codes.sort_unstable();
        shows(&codes);
    }
    w.shutdown().unwrap();
}

/// The clock moves by less than an interval in all, so no file here is an interval's.
#[test]
fn a_reason_that_joins_another_is_in_the_status_file_before_the_interval() {
    let fs = MemFs::new();
    fs.set_total_space(TOTAL);
    fs.set_free_space(TOTAL / 2);
    let r = open("joins", Arc::new(fs.clone()));
    let w = &r.w;
    let shows = |codes: &[u16]| {
        r.clock.advance(Duration::from_secs(2));
        until(&format!("the file never showed {codes:?}"), || {
            status_file(&fs, w).is_some_and(|f| f.reasons == codes)
        });
    };
    shows(&[]);
    lock(&w.counters).start_unreadable.push(3);
    shows(&[reason::SEGMENT_UNREADABLE]);
    lock(&w.counters).unchecked_readings = 1;
    shows(&[reason::SEGMENT_UNREADABLE, reason::LOCAL_DATA_UNREADABLE]);
    w.shutdown().unwrap();
}

fn ops_here(ops: &Ops) -> BTreeMap<&'static str, u64> {
    let me = std::thread::current().name().unwrap().to_owned();
    ops.lock()
        .unwrap()
        .iter()
        .filter(|((t, _), _)| *t == me)
        .map(|((_, op), n)| (*op, *n))
        .collect()
}

/// The hour's growth sample is the one file a healthy store's hook touches.
#[test]
fn a_healthy_stores_hook_reads_and_writes_only_the_growth_samples_once_an_hour() {
    const HOUR: Duration = Duration::from_secs(3_600);
    for compaction in [true, false] {
        let fs = Counting::default();
        let ops = fs.ops.clone();
        let samples = |fs: &Counting| {
            let f = fs.open(
                std::path::Path::new(&format!("durable-unit/reasons/cheap-{compaction}"))
                    .join(crate::disk::SAMPLES_FILE)
                    .as_path(),
                kvik_log::fs::OpenMode::Read,
            );
            f.map_or(0, |f| (f.len().unwrap() - 16) / 16)
        };
        let fs = Arc::new(fs);
        let r = open_with(&format!("cheap-{compaction}"), fs.clone(), compaction);
        emit(&r.w, &r.clock, 1.0);
        // The first look reads the samples kept, and what the log recorded where no acknowledgement names it.
        until("the first look took no sample", || {
            assert_eq!(r.w.sources.kept(), Some(Vec::new()));
            samples(&fs) == 1
        });
        ops.lock().unwrap().clear();
        for _ in 0..5 {
            r.clock.advance(2 * STATUS_INTERVAL);
            assert_eq!(r.w.sources.kept(), Some(Vec::new()));
        }
        assert_eq!(ops_here(&ops), BTreeMap::from([("free_space", 5)]));
        assert_eq!(samples(&fs), 1);
        r.clock.advance(HOUR);
        until("the hour's sample was not taken", || {
            assert_eq!(r.w.sources.kept(), Some(Vec::new()));
            samples(&fs) == 2
        });
        r.w.shutdown().unwrap();
    }
}

#[test]
fn a_long_manifest_is_told_by_the_hook_and_measured_again_by_a_caller_or_after_an_hour() {
    let r = open("manifest-long", Arc::new(MemFs::new()));
    let s = &r.w.sources;
    let long = |bytes| Some(Reason::ManifestLong { bytes });
    let hold = |bytes| lock(&s.last).manifest = Some((Duration::ZERO, bytes));
    hold(LONG_MANIFEST_FILE - 1);
    assert_eq!(s.manifest_long(Ask::Hook, HOUR / 2), None);
    hold(LONG_MANIFEST_FILE);
    assert_eq!(
        s.manifest_long(Ask::Hook, HOUR / 2),
        long(LONG_MANIFEST_FILE)
    );
    assert!(long(1).unwrap().needs_attention());
    assert_eq!(s.manifest_long(Ask::Hook, HOUR), None);
    hold(LONG_MANIFEST_FILE);
    assert_eq!(s.manifest_long(Ask::Caller, HOUR / 2), None);
    r.w.shutdown().unwrap();
}

#[test]
fn a_busy_disk_watch_leaves_the_hook_its_last_level_unless_a_mark_holds() {
    let r = open("disk-held", Arc::new(MemFs::new()));
    let s = &r.w.sources;
    // Held first: the store's own hook keeps its answer too.
    let disk = lock(&s.disk);
    let kept = Reason::DiskFilling {
        paths: vec![PathKind::Hot],
        level: FillLevel::Warning,
        used: Some(0.95),
        free: 1,
        days_left: None,
    };
    lock(&s.last).filling = Some(kept.clone());
    assert_eq!(s.filling(Ask::Hook, false), Some(kept));
    assert_eq!(s.filling(Ask::Hook, true), None);
    drop(disk);
    r.w.shutdown().unwrap();
}

#[test]
fn a_known_loss_is_read_again_only_at_a_change_or_an_interval() {
    let fs = MemFs::new();
    let r = open("loss", Arc::new(fs.clone()));
    let id = emit(&r.w, &r.clock, 1.0);
    r.w.shutdown().unwrap();
    drop(r.w);
    let r = Rig {
        w: Writer::open(&r.config).unwrap(),
        ..r
    };
    let w = &r.w;
    assert_eq!(w.sources.kept(), Some(Vec::new()));
    // A read that failed is no healthy store: its error stays until a read passes.
    fs.fail_opens(Some("log"));
    fs.fail_reads(Some("log"));
    let failed = || {
        w.sources
            .kept()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Reason::LossesUnknown { .. }))
    };
    let r2 = Reading::new(id, r.clock.wall(), Value::F64(2.0));
    let _ = w.emit(&[r2], Intent::Normal, true).unwrap();
    until("the failed read was never reported", || {
        listed(w)
            .iter()
            .any(|r| matches!(r, Reason::LossesUnknown { .. }))
    });
    assert!(failed());
    fs.fail_opens(None);
    fs.fail_reads(None);
    assert!(failed(), "read again before the interval");
    r.clock.advance(STATUS_INTERVAL);
    // The hook may hold the watch, and the answer is then the last one.
    until("not read again after the interval", || !failed());
    w.shutdown().unwrap();
}

#[test]
fn a_held_deliverer_or_loss_watch_does_not_block_the_hook_which_keeps_its_last_answer() {
    let r = open("held", Arc::new(MemFs::new()));
    emit(&r.w, &r.clock, 1.0);
    let s = r.w.sources.clone();
    let hub = r.w.hub.as_ref().unwrap();
    hub.run_quiet(|d, _| [1, 2].map(|file_id| d.note_unread(file_id, 0, 1)));
    let regions = Reason::LocalDataUnreadable {
        readings: 0,
        deliveries: 0,
        evaluations: 0,
        regions: 2,
    };
    // Held first: the store's own hook looks once a second too.
    let deliverer = hub.hold();
    let watch = lock(&r.w.reports.watch);
    // Not quiet, so the losses are asked for, and an interval past the last answer.
    r.w.reports
        .failed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let ask = |s: Arc<Sources>| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(s.kept()));
        rx.recv_timeout(Duration::from_secs(30))
            .expect("the hook waited")
    };
    assert_eq!(ask(s.clone()), None, "no loss was ever read");
    let hook = crate::durable::derived::Hook::over(s.clone());
    assert_eq!(SealHook::status(&hook), None);
    let last = hook.stop_status().expect("a clean stop goes unmarked");
    assert_eq!((last.health, last.partial), (health::OK, true));
    lock(&s.last).losses = Some((
        s.seen(),
        Losses {
            open: Vec::new(),
            error: Some("old".into()),
        },
    ));
    r.clock.advance(2 * STATUS_INTERVAL);
    assert_eq!(
        ask(s.clone()),
        Some(vec![
            Reason::LossesUnknown {
                error: "old".into()
            },
            regions.clone(),
        ])
    );
    drop((deliverer, watch));
    until("the hook never asked again", || {
        ask(s.clone()) == Some(vec![regions.clone()])
    });
    r.w.shutdown().unwrap();
}

/// The store turned read-only: a fault of the log's, one of the hub's and a restore's claim.
#[test]
fn a_fault_writes_one_last_status_file_with_the_read_only_level() {
    type Faulted = fn(&Rig, &MemFs);
    let faults: [(&str, Faulted); 3] = [
        ("log", |r, fs| {
            let other = std::io::ErrorKind::Other;
            fs.fail_nth(kvik_log::fs::FaultOp::Sync, ".open", 0, other);
            let id = SeriesId(1);
            let reading = Reading::new(id, r.clock.wall(), Value::F64(2.0));
            let _ = r.w.emit(&[reading], Intent::Normal, true);
        }),
        ("hub", |r, _| {
            let e = std::io::Error::other("no space");
            r.w.hub.as_ref().unwrap().failed(&e);
        }),
        ("superseded", |r, _| r.w.supersede(4)),
    ];
    for (name, fault) in faults {
        let fs = MemFs::new();
        let r = open(&format!("last-{name}"), Arc::new(fs.clone()));
        emit(&r.w, &r.clock, 1.0);
        let shown = || status_file(&fs, &r.w);
        until("no status file", || {
            r.clock.advance(Duration::from_secs(2));
            shown().is_some_and(|f| f.health == health::OK && f.reasons.is_empty())
        });
        lock(&r.w.counters).unchecked_readings = 1;
        let codes = vec![reason::LOCAL_DATA_UNREADABLE];
        until("the reason never came", || {
            r.clock.advance(Duration::from_secs(2));
            shown().is_some_and(|f| f.reasons == codes)
        });
        fault(&r, &fs);
        until(&format!("{name}: no last status file"), || {
            r.clock.advance(Duration::from_secs(2));
            shown().is_some_and(|f| f.health == health::READ_ONLY)
        });
        let last = shown().unwrap();
        assert_eq!((last.reasons, last.pressure, last.flags), (codes, false, 0));
        let batches = |f: &StatusFile| f.counter(kvik_log::directory::status::counter::BATCHES);
        assert!(batches(&shown().unwrap()).is_some_and(|n| n > 0));
        let ids = || kvik_log::directory::generations(&fs, r.w.dir(), Family::Status);
        // The new file is in place before the older one is removed (format A.18).
        until("the older status file stayed", || ids().len() == 1);
        let before = ids();
        let hook = crate::durable::derived::Hook::over(r.w.sources.clone());
        assert!(hook.stop_status().is_none(), "{name}: a clean stop");
        for _ in 0..4 {
            r.clock.advance(STATUS_INTERVAL + Duration::from_secs(1));
            std::thread::sleep(Duration::from_millis(500));
        }
        assert_eq!(ids(), before);
        let _ = r.w.shutdown();
        assert_eq!(ids(), before);
    }
}

/// The clock stands still from before the fault on, so no timer of the maintenance thread comes due.
#[test]
fn a_fault_of_the_log_writes_the_last_status_file_without_waiting_for_a_timer() {
    let fs = MemFs::new();
    let r = open_with("last-at-once", Arc::new(fs.clone()), false);
    emit(&r.w, &r.clock, 1.0);
    let level = || status_file(&fs, &r.w).map(|f| f.health);
    until("no status file", || {
        r.clock.advance(Duration::from_secs(2));
        level() == Some(health::OK)
    });
    // Longer than the thread's longest wait, so that what the last advance made due is done.
    std::thread::sleep(Duration::from_secs(2));
    let other = std::io::ErrorKind::Other;
    fs.fail_nth(kvik_log::fs::FaultOp::Sync, ".open", 0, other);
    let reading = Reading::new(SeriesId(1), r.clock.wall(), Value::F64(2.0));
    let _ = r.w.emit(&[reading], Intent::Normal, true);
    until("no last status file", || level() == Some(health::READ_ONLY));
    let _ = r.w.shutdown();
}

#[test]
fn a_disk_that_refuses_every_write_leaves_the_old_status_file() {
    let fs = MemFs::new();
    let r = open("refused", Arc::new(fs.clone()));
    emit(&r.w, &r.clock, 1.0);
    until("no status file", || {
        r.clock.advance(Duration::from_secs(2));
        status_file(&fs, &r.w).is_some_and(|f| f.health == health::OK && f.reasons.is_empty())
    });
    fs.crash_after(0);
    r.w.supersede(4);
    let ids = || kvik_log::directory::generations(&fs, r.w.dir(), Family::Status);
    let before = ids();
    for _ in 0..4 {
        r.clock.advance(STATUS_INTERVAL + Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(ids(), before);
    assert_eq!(status_file(&fs, &r.w).unwrap().health, health::OK);
    let _ = r.w.shutdown();
}

/// Holds `kvik-maint` in the creation of a log segment while set.
#[derive(Default)]
struct Creation {
    held: Mutex<bool>,
    cv: std::sync::Condvar,
}

impl Creation {
    fn on(fs: &MemFs) -> Arc<Creation> {
        let c = Arc::new(Creation::default());
        let at = c.clone();
        fs.set_sync_hook(Some(Arc::new(move |p: &std::path::Path| {
            let maint = std::thread::current().name() == Some("kvik-maint");
            if maint && p.extension().is_some_and(|e| e == "open") {
                drop(at.cv.wait_while(lock(&at.held), |h| *h).unwrap());
            }
        })));
        c
    }

    fn hold(&self, held: bool) {
        *lock(&self.held) = held;
        self.cv.notify_all();
    }
}

#[test]
fn an_ingest_wait_raises_the_level_only_from_ten_seconds() {
    let fs = MemFs::new();
    let creation = Creation::on(&fs);
    let r = open_with("wait", Arc::new(fs.clone()), false);
    let w = &r.w;
    let spec = SeriesSpec::new("a/b/text", Kind::Text, "");
    let id = w.define(&spec).unwrap();
    let hook = crate::durable::derived::Hook::over(w.sources.clone());
    let look = || kvik_log::writer::SealHook::status(&hook).unwrap();
    let waiting = |s: &StatusContent| s.reasons == [reason::INGEST_WAITING];
    let mut calls = Vec::new();
    for round in 0..2 {
        creation.hold(true);
        // Fills the segment in use and, if it was there, the one created ahead.
        until("ingest never waited", || {
            let text = Value::Text("x".repeat(250));
            let some: Vec<Reading> = (0..5_000)
                .map(|_| {
                    r.clock.advance(Duration::from_nanos(1));
                    Reading::new(id, r.clock.wall(), text.clone())
                })
                .collect();
            calls.push(w.emit(&some, Intent::Normal, true).unwrap());
            std::thread::sleep(Duration::from_millis(20));
            waiting(&look())
        });
        for (step, level) in [
            (Duration::ZERO, health::OK),
            (Duration::from_millis(9_900), health::OK),
            (Duration::from_millis(100), health::DEGRADED),
            (Duration::from_secs(60), health::DEGRADED),
        ] {
            r.clock.advance(step);
            let s = look();
            assert!(waiting(&s), "{round} {step:?}: {s:?}");
            assert!(s.pressure);
            assert_eq!(s.health, level, "{round} {step:?}");
        }
        creation.hold(false);
        until("the wait never ended", || {
            r.clock.advance(Duration::from_millis(10));
            look().reasons.is_empty()
        });
        assert_eq!((look().health, look().pressure), (health::OK, false));
    }
    drop(calls);
    r.w.shutdown().unwrap();
}

#[test]
fn disk_critical_raises_the_level_at_once_whatever_the_wait() {
    let waits = |w| Reason::IngestWaiting(w);
    let critical = Reason::DiskCritical { free: 1 };
    let low = Reason::DiskLow { free: 1 };
    let sealing = Reason::SealBlocked { file_id: 1 };
    for waited in [Duration::ZERO, WAIT_ATTENTION] {
        let level = |r: &[Reason]| status(r, waited).0;
        let disk = waits(Wait::DiskFull);
        assert_eq!(level(&[disk, critical.clone()]), health::CRITICAL);
        assert_eq!(
            level(&[waits(Wait::QueueFull), low.clone()]),
            health::DEGRADED
        );
        assert_eq!(
            level(&[waits(Wait::SealBlocked), sealing.clone()]),
            health::DEGRADED
        );
    }
    let short = WAIT_ATTENTION - Duration::from_nanos(1);
    let one = [waits(Wait::QueueFull)];
    assert_eq!(status(&one, short), (health::OK, vec![2]));
    assert_eq!(status(&one, WAIT_ATTENTION), (health::DEGRADED, vec![2]));
}

#[test]
fn what_the_hook_holds_ends_with_the_store() {
    let r = open("ends", Arc::new(MemFs::new()));
    let s = Arc::downgrade(&r.w.sources);
    r.w.shutdown().unwrap();
    drop(r.w);
    until("the sources outlive the store", || s.strong_count() == 0);
}
