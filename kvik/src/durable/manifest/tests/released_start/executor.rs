//! The release executor (chunk track design §6.2 C3f2, §6.5): X-1, X-3, X-8, the clocks, the read-back and the
//! fault loop of a release.

use super::*;
use crate::config::ReaderConfig;
use crate::durable::release_executor::{Did, Inputs, Records, Releaser};
use crate::env::Monotonic;
use crate::read::View;
use crate::store::Reader;
use crate::time::TimeRange;
use kvik_files::appender::{Appender, Opened};
use kvik_files::damage::Damaged;
use kvik_files::release::{Held, Rules};
use kvik_log::published::Published;

pub(super) const DAY: i64 = 24 * 3_600 * 1_000_000_000;
const HOUR_NS: u64 = 3_600 * 1_000_000_000;

pub(super) fn everything(r: &Rig, id: SeriesId) -> Vec<String> {
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    reader
        .facts(id, all, View::Current)
        .unwrap()
        .map(|f| format!("{:?}", f.unwrap()))
        .collect()
}

/// A closed store of three sealed segments, the lower two compacted and nothing released; with its facts.
pub(super) fn compacted(name: &str) -> (Rig, SeriesId, Vec<FileDescription>, Vec<String>) {
    let (r, w, id) = sealed_store(name, 3);
    let names = sealed_names(&r);
    let descs: Vec<_> = names.iter().map(|n| describe(&r, w.store_id, n)).collect();
    compact_and_release(&r, &w, 2, false);
    w.shutdown().unwrap();
    drop(w);
    let before = everything(&r, id);
    assert!(!before.is_empty());
    (r, id, descs, before)
}

pub(super) fn appender(r: &Rig) -> Appender {
    match Appender::open(
        &r.fs,
        &r.dir,
        kvik_log::store::read_descriptor(&r.fs, &r.dir)
            .unwrap()
            .store_id,
        0,
    )
    .unwrap()
    {
        Opened::Ready(a) => *a,
        Opened::Corrupt(_) => panic!("a corrupt manifest"),
    }
}

/// The executor with the table the compactor passes it (Q-7095).
pub(super) struct TestReleaser {
    pub(super) rel: Releaser,
    leases: kvik_log::lease::LeaseTable,
}

impl TestReleaser {
    pub(super) fn stats(&self) -> &crate::durable::release_executor::ReleaseStats {
        self.rel.stats()
    }
}

pub(super) fn releaser() -> TestReleaser {
    let rules = Rules {
        release_after: Some(Duration::from_secs(7 * 24 * 3_600)),
        grace: Duration::from_secs(3_600),
    };
    TestReleaser {
        rel: Releaser::new(Monotonic(0), rules),
        leases: kvik_log::lease::LeaseTable::new([0; 16]),
    }
}

pub(super) struct At {
    pub(super) now: i64,
    pub(super) synchronised: bool,
    pub(super) monotonic: Monotonic,
}

/// Eight days on the engine clock and two hours on the monotonic one past the store's last write.
pub(super) fn later(r: &Rig) -> At {
    At {
        now: r.clock.wall().0 + 8 * DAY,
        synchronised: true,
        monotonic: Monotonic(2 * HOUR_NS),
    }
}

pub(super) fn step(
    rel: &mut TestReleaser,
    a: &mut impl Records,
    r: &Rig,
    at: &At,
    damaged: &BTreeSet<FileRef>,
) -> io::Result<Did> {
    step_on(rel, a, r, &r.fs, at, damaged)
}

/// [`step`] with the executor reading through `fs`.
pub(super) fn step_on(
    rel: &mut TestReleaser,
    a: &mut impl Records,
    r: &Rig,
    fs: &dyn kvik_log::fs::Fs,
    at: &At,
    damaged: &BTreeSet<FileRef>,
) -> io::Result<Did> {
    let damaged = &Damaged::of(damaged.iter().copied(), a.appender().catalogue());
    let x = Inputs {
        fs,
        dir: &r.dir,
        store_id: kvik_log::store::read_descriptor(&r.fs, &r.dir)
            .unwrap()
            .store_id,
        now: at.now,
        synchronised: at.synchronised,
        monotonic: at.monotonic,
        damaged,
        backup: None,
        budget: 4_096,
    };
    rel.rel.step(a, &x, &mut rel.leases)
}

/// Steps until nothing is left to do or a check holds; the outcomes, reads left out.
pub(super) fn drive(rel: &mut TestReleaser, a: &mut Appender, r: &Rig, at: &At) -> Vec<Did> {
    let mut out = Vec::new();
    for _ in 0..10_000 {
        match step(rel, a, r, at, &BTreeSet::new()).unwrap() {
            Did::Read => {}
            d @ (Did::Nothing | Did::Held(_)) => {
                out.push(d);
                return out;
            }
            d => out.push(d),
        }
    }
    panic!("no end: {out:?}")
}

pub(super) fn present(r: &Rig, d: &FileDescription) -> bool {
    let name = SegmentName {
        generation: d.generation,
        file_id: d.file_id,
        sealed: true,
    };
    r.fs.paths()
        .contains(&r.dir.join(LOG_DIR).join(name.to_string()))
}

#[test]
fn a_release_records_the_compacted_segments_once_then_unlinks_each_and_every_answer_stays_the_same()
{
    let (r, id, descs, before) = compacted("exec-release");
    let mut a = appender(&r);
    let mut rel = releaser();
    let did = drive(&mut rel, &mut a, &r, &later(&r));
    let g = descs[0].generation;
    assert_eq!(
        did,
        vec![
            Did::Recorded((g, descs[0].file_id)),
            Did::Unlinked((g, descs[0].file_id)),
            Did::Unlinked((g, descs[1].file_id)),
            Did::Held(Held::NotCompacted),
        ]
    );
    assert!(!present(&r, &descs[0]) && !present(&r, &descs[1]) && present(&r, &descs[2]));
    assert_eq!(rel.stats().released_segments, 2);
    drop(a);
    let w = Writer::open(&r.config).unwrap();
    assert!(matches!(w.health(), Health::Ok), "{:?}", w.health());
    w.shutdown().unwrap();
    assert_eq!(everything(&r, id), before, "X-3, X-8");
}

#[test]
fn the_hold_is_counted_from_the_last_commit_so_six_days_release_nothing() {
    let (r, _, descs, _) = compacted("exec-hold");
    let mut a = appender(&r);
    let at = At {
        now: r.clock.wall().0 + 6 * DAY,
        ..later(&r)
    };
    assert_eq!(
        drive(&mut releaser(), &mut a, &r, &at),
        vec![Did::Held(Held::Hold)]
    );
    assert!(present(&r, &descs[0]));
}

#[test]
fn a_forward_step_of_eight_days_is_held_until_the_monotonic_clock_has_seen_the_grace_hour() {
    let (r, _, descs, _) = compacted("exec-grace");
    let mut a = appender(&r);
    let mut rel = releaser();
    let early = At {
        monotonic: Monotonic(HOUR_NS / 2),
        ..later(&r)
    };
    assert_eq!(
        drive(&mut rel, &mut a, &r, &early),
        vec![Did::Held(Held::Grace)]
    );
    assert!(present(&r, &descs[0]));
    let did = drive(&mut rel, &mut a, &r, &later(&r));
    assert_eq!(
        did[0],
        Did::Recorded((descs[0].generation, descs[0].file_id))
    );
}

#[test]
fn an_unsynchronised_or_stepped_back_clock_releases_nothing() {
    let (r, _, descs, _) = compacted("exec-clock");
    let mut a = appender(&r);
    let unsynced = At {
        synchronised: false,
        ..later(&r)
    };
    assert_eq!(
        drive(&mut releaser(), &mut a, &r, &unsynced),
        vec![Did::Held(Held::Unsynchronised)]
    );
    let back = At {
        now: r.clock.wall().0 - DAY,
        ..later(&r)
    };
    assert_eq!(
        drive(&mut releaser(), &mut a, &r, &back),
        vec![Did::Held(Held::Hold)]
    );
    assert!(present(&r, &descs[0]));
}

#[test]
fn a_holder_that_reads_back_different_bytes_is_never_released() {
    let (r, _, descs, _) = compacted("exec-mismatch");
    let data = r.dir.join("data");
    let holder =
        r.fs.paths()
            .into_iter()
            .find(|p| p.starts_with(&data))
            .unwrap();
    let f =
        r.fs.open(&holder, kvik_log::fs::OpenMode::ReadWrite)
            .unwrap();
    let mut b = [0u8; 1];
    f.read_at(&mut b, 100).unwrap();
    b[0] ^= 0xff;
    f.write_at(&b, 100).unwrap();
    drop(f);
    let mut a = appender(&r);
    let mut rel = releaser();
    let did = drive(&mut rel, &mut a, &r, &later(&r));
    assert!(
        matches!(did[..], [Did::Held(Held::NoDeviceReadBack(_))]),
        "{did:?}"
    );
    assert_eq!(rel.stats().read_back_mismatches, 1);
    assert!(present(&r, &descs[0]));
}

#[test]
fn a_holder_marked_damaged_between_the_record_and_the_unlink_keeps_the_segment() {
    let (r, _, descs, _) = compacted("exec-damaged");
    let mut a = appender(&r);
    let mut rel = releaser();
    let at = later(&r);
    let none = BTreeSet::new();
    let recorded = loop {
        match step(&mut rel, &mut a, &r, &at, &none).unwrap() {
            Did::Read => {}
            d => break d,
        }
    };
    assert_eq!(
        recorded,
        Did::Recorded((descs[0].generation, descs[0].file_id))
    );
    let damaged: BTreeSet<FileRef> = a
        .catalogue()
        .live()
        .filter(|f| f.description.kind == kvik_files::desc::kind::COMPACTED)
        .map(|f| f.description.file_ref())
        .collect();
    let held = step(&mut rel, &mut a, &r, &at, &damaged).unwrap();
    assert!(
        matches!(held, Did::Held(Held::HolderNotLive(_))),
        "{held:?}"
    );
    assert_eq!(rel.stats().held_at_unlink, 1);
    assert!(
        present(&r, &descs[0]),
        "X-1: the first check's value unlinks nothing"
    );
}

#[test]
fn a_record_found_at_a_start_unlinks_nothing_until_this_process_has_read_back_and_checked_again() {
    let (r, _, descs, _) = compacted("exec-restart");
    let mut a = appender(&r);
    let at = later(&r);
    let mut rel = releaser();
    loop {
        if let Did::Recorded(_) = step(&mut rel, &mut a, &r, &at, &BTreeSet::new()).unwrap() {
            break;
        }
    }
    drop(rel);
    drop(a);
    let mut a = appender(&r);
    let mut rel = releaser();
    let early = At {
        now: r.clock.wall().0 + 6 * DAY,
        ..later(&r)
    };
    assert_eq!(
        drive(&mut rel, &mut a, &r, &early),
        vec![Did::Held(Held::Hold)]
    );
    assert!(present(&r, &descs[0]));
    let first = step(&mut rel, &mut a, &r, &at, &BTreeSet::new()).unwrap();
    assert_eq!(
        first,
        Did::Read,
        "a fresh read-back of this process run comes first"
    );
    let did = drive(&mut rel, &mut a, &r, &at);
    assert_eq!(
        did[0],
        Did::Unlinked((descs[0].generation, descs[0].file_id))
    );
}

/// A crash at every file operation of a release, each followed by a restart or a partial power loss: the store
/// opens with every answer unchanged and no loss, and a later executor finishes the release (X-3, X-5, X-8).
#[test]
fn a_crash_at_any_operation_of_a_release_loses_no_answer() {
    let (r, id, descs, before) = compacted("exec-faults");
    let clean = r.fs.snapshot();
    let mut runs = 0;
    let mut untouched = 0;
    for n in 0..120 {
        for power in [false, true] {
            let fs = clean.snapshot();
            let mut run = Rig {
                config: super::super::config_on(&fs, &r.clock, &r.dir, true),
                fs,
                clock: r.clock.clone(),
                dir: r.dir.clone(),
            };
            let mut a = appender(&run);
            let mut rel = releaser();
            run.fs.crash_after(n);
            let at = later(&run);
            for _ in 0..10_000 {
                match step(&mut rel, &mut a, &run, &at, &BTreeSet::new()) {
                    Err(_) | Ok(Did::Nothing | Did::Held(_)) => break,
                    Ok(_) => {}
                }
            }
            drop(rel);
            drop(a);
            untouched += usize::from(!run.fs.crashed());
            if power {
                run.power_loss_partial(n as u64);
            } else {
                run.fs.restart();
            }
            let check = |what: &str| {
                let w =
                    Writer::open(&run.config).unwrap_or_else(|e| panic!("{what} {n} {power}: {e}"));
                assert!(w.losses().is_empty(), "{what} {n} {power}: a loss");
                w.shutdown().unwrap();
                drop(w);
                assert_eq!(everything(&run, id), before, "{what} {n} {power}");
            };
            check("after the crash");
            let mut a = appender(&run);
            drive(&mut releaser(), &mut a, &run, &at);
            drop(a);
            assert!(
                !present(&run, &descs[0]) && !present(&run, &descs[1]),
                "{n} {power}"
            );
            check("after the release");
            runs += 1;
        }
    }
    assert!(runs >= 200);
    assert!(
        untouched > 0,
        "every operation of a release was a crash point"
    );
}

#[test]
fn a_failed_residence_write_becomes_the_stores_write_failure() {
    let (r, _, descs, _) = compacted("exec-write-fault");
    let fault = Arc::new(Mutex::new(None));
    let published = Published::default();
    let mut m = StoreManifest {
        latch: Arc::default(),
        appender: appender(&r),
        synced: Box::new(|| (u32::MAX, u64::MAX)),
        fault: fault.clone(),
        published: published.clone(),
        acks: Arc::default(),
        rebuilds: Arc::default(),
        damaged: Default::default(),
    };
    let before = published.epoch();
    let mut rel = releaser();
    let at = later(&r);
    r.fs.fail_nth(FaultOp::Write, MANIFEST, 0, io::ErrorKind::Other);
    let mut failed = false;
    for _ in 0..10_000 {
        match step(&mut rel, &mut m, &r, &at, &BTreeSet::new()) {
            Ok(Did::Read) => {}
            Err(_) => {
                failed = true;
                break;
            }
            Ok(d) => panic!("{d:?}"),
        }
    }
    assert!(failed);
    assert_eq!(rel.stats().step_errors, 1);
    assert!(lock(&fault).is_some(), "Q-4530: the store's fault is set");
    assert_eq!(
        published.epoch(),
        before,
        "no announce before the record is synced"
    );
    assert!(present(&r, &descs[0]));
}

#[test]
fn a_read_back_on_a_file_system_that_keeps_its_cache_is_not_repeated_and_releases_nothing() {
    let (r, _, descs, _) = compacted("exec-cache-kept");
    r.fs.without_cache_drop(true);
    let mut a = appender(&r);
    let mut rel = releaser();
    let at = later(&r);
    let mut reads = 0;
    let held = loop {
        match step(&mut rel, &mut a, &r, &at, &BTreeSet::new()).unwrap() {
            Did::Read => {
                reads += 1;
                assert!(reads < 10_000, "Q-4531: no read-back loop");
            }
            d => break d,
        }
    };
    assert!(
        matches!(held, Did::Held(Held::NoDeviceReadBack(_))),
        "{held:?}"
    );
    assert_eq!(rel.stats().read_back_cache_kept, 1);
    assert!(rel.stats().awaiting_why.is_some());
    assert_eq!(
        step(&mut rel, &mut a, &r, &at, &BTreeSet::new()).unwrap(),
        held,
        "held again without a new read-back"
    );
    assert!(present(&r, &descs[0]));
}

#[test]
fn a_failed_settle_of_the_record_becomes_the_stores_write_failure() {
    let (r, _, descs, _) = compacted("exec-settle-fault");
    let fault = Arc::new(Mutex::new(None));
    let published = Published::default();
    let mut m = StoreManifest {
        latch: Arc::default(),
        appender: appender(&r),
        synced: Box::new(|| (u32::MAX, u64::MAX)),
        fault: fault.clone(),
        published: published.clone(),
        acks: Arc::default(),
        rebuilds: Arc::default(),
        damaged: Default::default(),
    };
    let before = published.epoch();
    let mut rel = releaser();
    let at = later(&r);
    loop {
        if let Did::Recorded(_) = step(&mut rel, &mut m, &r, &at, &BTreeSet::new()).unwrap() {
            break;
        }
    }
    let recorded = published.epoch();
    assert!(recorded > before, "the synced record is announced");
    r.fs.fail_syncs(true);
    let next = step(&mut rel, &mut m, &r, &at, &BTreeSet::new());
    r.fs.fail_syncs(false);
    assert!(next.is_err(), "{next:?}");
    assert_eq!(
        published.epoch(),
        recorded,
        "the failed settle announces nothing"
    );
    assert!(lock(&fault).is_some(), "Q-4530: the store's fault is set");
    assert!(present(&r, &descs[0]));
}

#[test]
fn a_holder_refused_as_unsupported_holds_the_unlink_as_the_job_judges_it() {
    let (r, _, descs, _) = compacted("exec-unsupported");
    let mut a = appender(&r);
    let mut rel = releaser();
    let at = later(&r);
    let none = BTreeSet::new();
    loop {
        if let Did::Recorded(_) = step(&mut rel, &mut a, &r, &at, &none).unwrap() {
            break;
        }
    }
    let latch = crate::durable::loss::Latch::default();
    for f in a
        .catalogue()
        .live()
        .filter(|f| f.description.kind == kvik_files::desc::kind::COMPACTED)
    {
        latch.mark_unsupported((f.description.generation, f.description.file_id));
    }
    let holds = crate::durable::compact::job::release_holds(&latch);
    let held = step(&mut rel, &mut a, &r, &at, &holds).unwrap();
    assert!(
        matches!(held, Did::Held(Held::HolderNotLive(_))),
        "{held:?}"
    );
    assert!(present(&r, &descs[0]));
}

/// Q-12875.
#[test]
fn a_residence_record_names_the_passing_prefix_and_no_segment_the_check_holds() {
    let (r, _, descs, _) = compacted("exec-prefix");
    let mut a = appender(&r);
    let mut rel = releaser();
    let commit = |d: &FileDescription| {
        let path = r.dir.join(LOG_DIR).join(
            SegmentName {
                generation: d.generation,
                file_id: d.file_id,
                sealed: true,
            }
            .to_string(),
        );
        let seal = kvik_log::directory::catalogue::read_trailer(&r.fs, &path);
        seal.unwrap().1.last_commit_time
    };
    // The hold of the first has ended and the second's has not: the holder is published long before either.
    let (first, second) = (commit(&descs[0]), commit(&descs[1]));
    assert!(first < second);
    let at = At {
        now: second + 7 * DAY - 1,
        ..later(&r)
    };
    let did = drive(&mut rel, &mut a, &r, &at);
    let seg = (descs[0].generation, descs[0].file_id);
    assert_eq!(
        did,
        [
            Did::Recorded(seg),
            Did::Unlinked(seg),
            Did::Held(Held::Hold)
        ]
    );
    assert_eq!(a.catalogue().released().len(), 1);
}
