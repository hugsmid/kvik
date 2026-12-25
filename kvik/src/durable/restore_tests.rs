use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_backup::DriverFuture;
use kvik_backup::fake::{SinkFault, block_on};
use kvik_backup::keys::Keys;
use kvik_backup::plan::{PlanMode, fetch_set};
use kvik_backup::restore::{
    Prepared, RestoreDriver, RestoreError, RestoreProgress, RestoreStep, local_restore,
};
use kvik_files::MANIFEST_NEW;
use kvik_log::fs::MemFs;
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig};
use kvik_log::store::{LOCK, lock_dir};
use kvik_log::writer::SystemClock;

use super::*;
use crate::env::ManualClock;
use crate::{OpenError, StoreConfig};

#[allow(clippy::duplicate_mod, unused_imports, clippy::unwrap_used)]
#[path = "../../../backup/tests/support/mod.rs"]
mod support;
use support::{DIR, ID, KEY, bucket, claims, local, manifest, mem_with, sealed, source};

struct Rig {
    fs: MemFs,
    env: Env,
    clock: ManualClock,
}

fn rig() -> Rig {
    let clock = ManualClock::new(crate::time::Timestamp::from_secs(
        support::T0 / 1_000_000_000,
    ));
    let fs = MemFs::new();
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(fs.clone());
    env.background_timers = false;
    Rig { fs, env, clock }
}

/// Moves the manual clock on by each wait.
struct ClockPause(ManualClock);

impl Pause for ClockPause {
    fn pause(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.0.advance(d);
        Box::pin(std::future::ready(()))
    }
}

fn driver(
    sink: impl kvik_sink_api::BackupSink + 'static,
    r: &Rig,
    mode: PlanMode,
) -> Box<dyn RestoreDriver> {
    Box::new(support::restorer(sink, &r.fs, mode, KEY))
}

fn go(
    sink: impl kvik_sink_api::BackupSink + 'static,
    r: &Rig,
    mode: PlanMode,
) -> Result<Position, BackupError> {
    block_on(restore_with(
        driver(sink, r, mode),
        PathBuf::from(DIR),
        &r.env,
        &ClockPause(r.clock.clone()),
    ))
    .map(|r| r.restored_end)
}

fn st(r: &Rig) -> Option<Restored> {
    state(&r.env.fs, Path::new(DIR)).unwrap()
}

fn objects(n: u64) -> std::collections::BTreeMap<String, Vec<u8>> {
    bucket(&mut source(ID, n, false))
}

const END: Position = Position {
    generation: 0,
    sequence: 30,
};

/// Prepares and installs every file, as a run cut short before its mark.
fn without_mark(r: &Rig, mode: PlanMode) {
    let mut d = support::restorer(mem_with(&objects(3)), &r.fs, mode, KEY);
    support::restore(&mut d).unwrap();
}

#[test]
fn a_full_restore_returns_only_when_every_fetched_file_is_installed_or_lost() {
    let r = rig();
    let all = objects(3);
    let sink = Arc::new(mem_with(&all));
    sink.remove(&Keys::new(ID).file(&source(ID, 3, false).segments[1].0, 0));
    assert_eq!(go(sink.clone(), &r, PlanMode::Full).unwrap(), END);
    let s = st(&r).unwrap();
    assert!(s.unfinished.is_empty() && s.mark && !s.drill, "{s:?}");
    assert_eq!(
        manifest(&r.fs).1.len(),
        1,
        "the missing file is recorded lost"
    );
    let after = sink.objects();
    let g = s.start.generation;
    assert_eq!(claims(&after, ID).len(), 1);
    assert!(after.contains_key(&Keys::new(ID).claim(g)));
    assert!(after.contains_key(&Keys::new(ID).record(g, 1)));
    assert!(
        after
            .keys()
            .any(|k| k.contains(&format!("/uploaded/{g:08}/"))),
        "{:?}",
        after.keys()
    );
}

#[test]
fn a_full_restore_with_two_lost_files_records_both_before_it_returns() {
    let r = rig();
    let sink = Arc::new(mem_with(&objects(3)));
    for i in [0, 1] {
        sink.remove(&Keys::new(ID).file(&source(ID, 3, false).segments[i].0, 0));
    }
    assert_eq!(go(sink, &r, PlanMode::Full).unwrap(), END);
    let s = st(&r).unwrap();
    assert!(s.unfinished.is_empty() && s.mark, "{s:?}");
    assert_eq!(
        manifest(&r.fs).1.len(),
        2,
        "both missing files are recorded lost"
    );
}

/// Ends the call at its first retry, as a crash of the process would.
struct StopsAtRetry(Box<dyn RestoreDriver>);

impl RestoreDriver for StopsAtRetry {
    fn prepare<'a>(&'a mut self, wall: i64) -> DriverFuture<'a, Result<Prepared, RestoreError>> {
        self.0.prepare(wall)
    }
    fn step<'a>(&'a mut self, now: Duration) -> DriverFuture<'a, RestoreStep> {
        let inner = self.0.step(now);
        Box::pin(async move {
            match inner.await {
                RestoreStep::Retry { .. } => {
                    RestoreStep::Failed(RestoreError::Io(std::io::Error::other("stopped")))
                }
                s => s,
            }
        })
    }
    fn progress(&self) -> RestoreProgress {
        self.0.progress()
    }
}

#[test]
fn every_crash_point_of_a_full_restore_resumes_to_the_same_end() {
    let clean = Arc::new(mem_with(&objects(2)));
    let end = go(clean.clone(), &rig(), PlanMode::Full).unwrap();
    assert!(clean.ops() > 10, "{}", clean.ops());
    for n in 0..clean.ops() {
        let r = rig();
        let sink = Arc::new(mem_with(&objects(2)));
        sink.kill_at(Some(n));
        let stops = StopsAtRetry(driver(sink.clone(), &r, PlanMode::Full));
        let pause = ClockPause(r.clock.clone());
        let first = block_on(restore_with(Box::new(stops), DIR.into(), &r.env, &pause));
        sink.kill_at(None);
        let synced = local_restore(&local(&r.fs))
            .unwrap()
            .map(|l| l.record.generation);
        let claimed = claims(&sink.objects(), ID).len() as u32;
        assert_eq!(
            go(sink.clone(), &r, PlanMode::Full).unwrap(),
            end,
            "kill at {n}: {first:?}"
        );
        let g = st(&r).unwrap().start.generation;
        match synced {
            Some(s) => assert_eq!(g, s, "kill at {n}"),
            None => assert_eq!(g, claimed + 1, "kill at {n}"),
        }
    }
}

#[test]
fn a_drill_leaves_the_bucket_unchanged() {
    let r = rig();
    let all = objects(3);
    let sink = Arc::new(mem_with(&all));
    assert_eq!(go(sink.clone(), &r, PlanMode::Drill).unwrap(), END);
    assert_eq!(sink.objects(), all);
    let s = st(&r).unwrap();
    assert!(s.drill && s.mark && s.unfinished.is_empty(), "{s:?}");
}

#[test]
fn state_checks_the_fetch_set_of_the_record() {
    let r = rig();
    let mut d = support::restorer(mem_with(&objects(3)), &r.fs, PlanMode::Full, KEY);
    let p = block_on(d.prepare(100)).unwrap();
    let want: Vec<_> = fetch_set(&p.record)
        .iter()
        .map(|f| f.description.file_ref())
        .collect();
    assert_eq!(want.len(), 3);
    assert_eq!(st(&r).unwrap().unfinished, want);
    assert!(matches!(
        block_on(d.step(Duration::ZERO)),
        RestoreStep::Installed { .. }
    ));
    assert_eq!(st(&r).unwrap().unfinished, want[1..]);
}

#[test]
fn state_reports_no_mark_until_the_restore_writes_it() {
    for mode in [PlanMode::Full, PlanMode::Drill] {
        let r = rig();
        assert_eq!(st(&r), None);
        without_mark(&r, mode.clone());
        let s = st(&r).unwrap();
        assert!(s.unfinished.is_empty() && !s.mark, "{mode:?} {s:?}");
    }
}

#[test]
fn a_restore_resumed_after_every_file_is_in_writes_the_mark() {
    for mode in [PlanMode::Full, PlanMode::Drill] {
        let r = rig();
        without_mark(&r, mode.clone());
        let g = st(&r).unwrap().start.generation;
        let sink = Arc::new(mem_with(&objects(3)));
        assert_eq!(go(sink.clone(), &r, mode.clone()).unwrap(), END);
        let s = st(&r).unwrap();
        assert!(s.mark && s.start.generation == g, "{mode:?} {s:?}");
    }
}

#[test]
fn a_first_restore_into_a_directory_holding_only_its_lock_is_not_refused() {
    let r = rig();
    r.fs.create_dir_all(Path::new(DIR)).unwrap();
    drop(lock_dir(&r.fs, Path::new(DIR)).unwrap());
    assert!(r.fs.read(&Path::new(DIR).join(LOCK)).is_some());
    assert_eq!(
        go(mem_with(&objects(1)), &r, PlanMode::Full)
            .unwrap()
            .sequence,
        10
    );
}

#[test]
fn leftovers_beside_the_lock_are_cleared() {
    let r = rig();
    r.fs.create_dir_all(Path::new(DIR)).unwrap();
    drop(lock_dir(&r.fs, Path::new(DIR)).unwrap());
    let f =
        r.fs.open(
            &Path::new(DIR).join(MANIFEST_NEW),
            kvik_log::fs::OpenMode::CreateNew,
        )
        .unwrap();
    f.write_at(b"half", 0).unwrap();
    drop(f);
    assert_eq!(
        go(mem_with(&objects(1)), &r, PlanMode::Drill)
            .unwrap()
            .sequence,
        10
    );
    assert!(r.fs.read(&Path::new(DIR).join(MANIFEST_NEW)).is_none());
}

#[test]
fn a_second_restore_of_a_directory_under_restore_is_locked() {
    let r = rig();
    r.fs.create_dir_all(Path::new(DIR)).unwrap();
    let _held = lock_dir(&r.fs, Path::new(DIR)).unwrap();
    let e = go(mem_with(&objects(1)), &r, PlanMode::Full).unwrap_err();
    assert!(matches!(e, BackupError::Locked), "{e:?}");
}

fn put_file(fs: &MemFs, path: &str) {
    let path = Path::new(path);
    fs.create_dir_all(path.parent().unwrap()).unwrap();
    let f = fs.open(path, OpenMode::CreateNew).unwrap();
    f.write_at(b"kept", 0).unwrap();
}

#[test]
fn a_restore_refused_as_not_empty_leaves_no_lock() {
    for mode in [PlanMode::Full, PlanMode::Drill] {
        let r = rig();
        put_file(&r.fs, &format!("{DIR}/notes"));
        let before = r.fs.paths();
        let sink = Arc::new(mem_with(&objects(1)));
        let e = go(sink.clone(), &r, mode).unwrap_err();
        assert!(matches!(e, BackupError::NotEmpty), "{e:?}");
        assert_eq!((r.fs.paths(), sink.ops()), (before, 0));
    }
}

/// A live store's directory is not judged under its writer, whose files may be half made.
#[test]
fn a_restore_into_a_live_store_is_still_locked() {
    let r = rig();
    let config = StoreConfig::new(DIR, "Etc/UTC")
        .create_if_missing(true)
        .env(r.env.clone());
    let s = block_on(crate::Store::open(config)).unwrap();
    let e = go(mem_with(&objects(1)), &r, PlanMode::Full).unwrap_err();
    assert!(matches!(e, BackupError::Locked), "{e:?}");
    drop(s);
}

/// Q-13560.
#[test]
fn a_restore_inside_a_store_directory_is_refused_and_creates_nothing() {
    for (store, dir) in [
        ("live", "live/restored"),
        ("live", "live/data/restored"),
        ("/srv/live", "/srv/live/a/b"),
        ("", "restored"),
    ] {
        let r = rig();
        put_file(&r.fs, Path::new(store).join(STORE).to_str().unwrap());
        let before = r.fs.paths();
        let sink = Arc::new(mem_with(&objects(1)));
        let e = block_on(restore_with(
            driver(sink.clone(), &r, PlanMode::Full),
            dir.into(),
            &r.env,
            &ClockPause(r.clock.clone()),
        ))
        .unwrap_err();
        let shown = Path::new(if store.is_empty() { "." } else { store });
        assert!(
            matches!(&e, BackupError::InsideStore { store: s } if s == shown),
            "{dir}: {e:?}"
        );
        assert_eq!((r.fs.paths(), sink.ops()), (before, 0), "{dir}");
    }
}

#[test]
fn a_store_directory_does_not_lie_inside_itself_however_its_path_is_written() {
    for (store, dir, above) in [
        ("", ".", None),
        ("", "a/..", None),
        ("", "..", None),
        ("", "../a", None),
        ("", "/srv/a", None),
        ("", "./a", Some(".")),
        ("", "a/../b", Some(".")),
        ("", "a/../b/c", Some(".")),
        ("", "../y/z", None),
        ("", "x/../../y/z", None),
        ("", "../restores/today", None),
        ("live", "live/.", None),
        ("live", "live/a/..", None),
        ("live", "live/../other", None),
        ("live", "live/a/../b", Some("live")),
        ("live", "live/a/../b/c", Some("live")),
        ("live", "live/../other/drill", None),
        ("live", "live/../y/z/w", None),
        ("live", "new/../live/a", Some("live")),
        ("live", "new/../live", None),
        ("live", "new/../other/a", None),
        ("../live", "new/../../live/a", Some("../live")),
        (
            "live/../b/../live",
            "live/../b/../live/a",
            Some("live/../b/../live"),
        ),
        ("/srv/live", "/srv/live/a/../../other", None),
        ("/srv/live", "/srv/live/./a", Some("/srv/live")),
        ("/", "/srv", Some("/")),
    ] {
        let r = rig();
        put_file(&r.fs, Path::new(store).join(STORE).to_str().unwrap());
        assert_eq!(
            store_above(&r.fs, Path::new(dir)),
            above.map(PathBuf::from),
            "{store:?} {dir}"
        );
    }
}

/// Where `path` leads from the working directory `/v/w/x/y/z/q`, which no path of five parts leaves.
fn led_to(path: &Path) -> Vec<String> {
    let path = path.to_str().unwrap();
    let mut at: Vec<String> = if path.starts_with(std::path::is_separator) {
        Vec::new()
    } else {
        ["v", "w", "x", "y", "z", "q"].map(String::from).to_vec()
    };
    for part in path.split(std::path::is_separator) {
        match part {
            "" | "." => {}
            ".." => {
                at.pop();
            }
            name => at.push(name.into()),
        }
    }
    at
}

/// The shortest path to a directory [`led_to`] gave.
fn shortest(root: &str, to: &[String]) -> PathBuf {
    if root == "/" {
        return Path::new("/").join(to.join("/"));
    }
    let from = led_to(Path::new(""));
    let shared = from.iter().zip(to).take_while(|(a, b)| a == b).count();
    let ups = from[shared..].iter().map(|_| "..");
    ups.chain(to[shared..].iter().map(String::as_str)).collect()
}

/// Every path of up to five parts from `.`, `..` and two names.
fn paths_of_dots_and_names() -> Vec<Vec<&'static str>> {
    let mut paths = vec![Vec::new()];
    let mut from = 0;
    for _ in 0..5 {
        let to = paths.len();
        for i in from..to {
            for part in [".", "..", "a", "b"] {
                let mut longer: Vec<&'static str> = paths[i].clone();
                longer.push(part);
                paths.push(longer);
            }
        }
        from = to;
    }
    assert_eq!(paths.len(), 1 + 4 + 16 + 64 + 256 + 1_024);
    paths
}

#[test]
fn every_path_of_dots_and_names_finds_the_store_above_it_and_no_other() {
    let paths = paths_of_dots_and_names();
    let mut found = 0;
    for (root, parts) in paths.iter().flat_map(|p| [("", p), ("/", p)]) {
        let written = |n: usize| PathBuf::from(format!("{root}{}", parts[..n].join("/")));
        let dir = written(parts.len());
        let target = led_to(&dir);
        // `MemFs` does not resolve `..`, so a store has its file under each way the path spells its directory.
        let mut stores: BTreeMap<Vec<String>, BTreeSet<PathBuf>> = BTreeMap::new();
        for spelt in (0..=parts.len()).map(written) {
            stores.entry(led_to(&spelt)).or_default().insert(spelt);
        }
        for (store, spellings) in stores {
            let fs = MemFs::new();
            for s in &spellings {
                put_file(&fs, s.join(STORE).to_str().unwrap());
            }
            let above = target.len() > store.len() && target.starts_with(&store);
            let got = store_above(&fs, &dir).map(|p| led_to(&p));
            assert_eq!(got, above.then_some(store), "{dir:?} {spellings:?}");
            found += usize::from(above);
        }
    }
    assert!(found > 1_000, "{found}");
}

/// Q-13560: `new/..` opens nothing while `new` is missing, and the restore would create it.
#[test]
fn every_path_through_missing_names_finds_the_store_above_it_and_no_other() {
    let paths = paths_of_dots_and_names();
    let mut found = 0;
    for (root, parts) in paths.iter().flat_map(|p| [("", p), ("/", p)]) {
        let written = |n: usize| PathBuf::from(format!("{root}{}", parts[..n].join("/")));
        let dir = written(parts.len());
        let target = led_to(&dir);
        let stores: BTreeSet<_> = (0..=parts.len()).map(|n| led_to(&written(n))).collect();
        for store in stores {
            let fs = MemFs::new();
            put_file(&fs, shortest(root, &store).join(STORE).to_str().unwrap());
            let above = target.len() > store.len() && target.starts_with(&store);
            let got = store_above(&fs, &dir).map(|p| led_to(&p));
            assert_eq!(got, above.then_some(store), "{dir:?}");
            found += usize::from(above);
        }
    }
    assert!(found > 1_000, "{found}");
}

/// Tries a `Store::open` of the directory at its first step.
struct OpensMidway {
    inner: Box<dyn RestoreDriver>,
    env: Env,
    seen: Arc<Mutex<Option<String>>>,
}

impl RestoreDriver for OpensMidway {
    fn prepare<'a>(&'a mut self, wall: i64) -> DriverFuture<'a, Result<Prepared, RestoreError>> {
        self.inner.prepare(wall)
    }
    fn step<'a>(&'a mut self, now: Duration) -> DriverFuture<'a, RestoreStep> {
        let mut seen = self.seen.lock().unwrap();
        if seen.is_none() {
            let config = StoreConfig::new(DIR, "Etc/UTC")
                .create_if_missing(true)
                .env(self.env.clone());
            *seen = Some(match block_on(crate::Store::open(config)) {
                Ok(_) => "opened".into(),
                Err(e) => format!("{e:?}"),
            });
        }
        self.inner.step(now)
    }
    fn progress(&self) -> RestoreProgress {
        self.inner.progress()
    }
}

#[test]
fn an_open_during_a_restore_is_locked() {
    let r = rig();
    let seen = Arc::new(Mutex::new(None));
    let d = OpensMidway {
        inner: driver(mem_with(&objects(1)), &r, PlanMode::Full),
        env: r.env.clone(),
        seen: seen.clone(),
    };
    block_on(restore_with(
        Box::new(d),
        DIR.into(),
        &r.env,
        &ClockPause(r.clock.clone()),
    ))
    .unwrap();
    assert_eq!(
        seen.lock().unwrap().as_deref(),
        Some(format!("{:?}", OpenError::Locked).as_str())
    );
}

#[test]
fn a_drill_directory_resumed_as_full_is_refused_and_the_reverse() {
    for (first, then) in [
        (PlanMode::Drill, PlanMode::Full),
        (PlanMode::Full, PlanMode::Drill),
    ] {
        let r = rig();
        let mut d = support::restorer(mem_with(&objects(2)), &r.fs, first.clone(), KEY);
        block_on(d.prepare(100)).unwrap();
        match go(mem_with(&objects(2)), &r, then.clone()) {
            Err(BackupError::RestoreFailed { file_id: 0, reason }) => {
                assert!(reason.contains("other mode"), "{reason}")
            }
            other => panic!("{first:?} then {then:?}: {other:?}"),
        }
    }
}

#[test]
fn a_lagging_listing_in_a_drill_records_no_loss() {
    let r = rig();
    let src = source(ID, 3, false);
    let sink = mem_with(&objects(3));
    for (d, _) in &src.segments {
        sink.fault(&Keys::new(ID).file(d, 0), Some(SinkFault::Lagging));
    }
    assert_eq!(go(sink, &r, PlanMode::Drill).unwrap(), END);
    assert!(manifest(&r.fs).1.is_empty());
    assert!(st(&r).unwrap().unfinished.is_empty());
}

#[test]
fn a_log_reader_on_a_drill_directory_reads_to_its_restored_end() {
    let r = rig();
    let mut src = source(ID, 0, false);
    src.segments = vec![sealed(1, 1, 3), sealed(2, 4, 2)];
    let end = go(mem_with(&bucket(&mut src)), &r, PlanMode::Drill).unwrap();
    assert_eq!((end.generation, end.sequence), (0, 5));
    let s = st(&r).unwrap();
    assert!(s.drill && s.mark);
    let mut cfg = ReaderConfig::new(
        DIR,
        r.env.fs.clone(),
        Arc::new(SystemClock::default()),
        Some([3; 16]),
        [9; 16],
    );
    cfg.set_aside = s.start.set_aside.clone();
    let mut reader = LogReader::open(cfg).unwrap();
    let read: BTreeSet<(u32, u64)> = reader
        .refresh()
        .unwrap()
        .events
        .into_iter()
        .filter_map(|e| match e {
            ReadEvent::Batch(b) => Some((b.first.generation, b.first.sequence)),
            _ => None,
        })
        .collect();
    assert_eq!(read, (1..=5).map(|s| (0, s)).collect());
    reader.close().unwrap();
}

/// Q-13039.
#[test]
fn several_stores_are_told_by_id_up_to_eight_of_them() {
    let text = |n: u8| {
        let store_ids = (1..=n).map(|b| [b; 16]).collect();
        BackupError::SeveralStores { store_ids }.to_string()
    };
    let [a, b, h] = ["01", "02", "08"].map(|x| x.repeat(16));
    assert_eq!(text(2), format!("the bucket holds 2 stores: {a}, {b}"));
    assert!(text(8).ends_with(&h), "{}", text(8));
    let ten = text(10);
    assert!(ten.starts_with(&format!("the bucket holds 10 stores: {a}, ")));
    assert!(ten.ends_with(&format!("{h}, and 2 more")), "{ten}");
}

#[test]
fn restore_errors_map_as_the_api_table_says() {
    use kvik_backup::plan::PlanError;
    let dir = Path::new(DIR);
    let m = |e| format!("{:?}", mapped(e, dir));
    assert_eq!(m(RestoreError::WrongKey), "WrongKey");
    assert_eq!(m(RestoreError::NotEmpty), "NotEmpty");
    assert_eq!(
        m(RestoreError::InService { generation: 3 }),
        "InService { generation: 3 }"
    );
    assert_eq!(m(RestoreError::NoStore), "NoStore");
    assert_eq!(m(RestoreError::Plan(PlanError::NoRecords)), "NoStore");
    assert_eq!(
        m(RestoreError::SeveralStores(vec![[1; 16]])),
        format!(
            "{:?}",
            BackupError::SeveralStores {
                store_ids: vec![[1; 16]]
            }
        )
    );
    assert_eq!(
        m(RestoreError::Superseded { by: 4 }),
        "Superseded { generation: 4 }"
    );
    assert_eq!(
        m(RestoreError::BrokenChain {
            generation: 2,
            epoch: 5,
            previous: 3
        }),
        "BrokenChain { generation: 2, epoch: 5 }"
    );
    assert!(
        m(RestoreError::MarkerMissing { generation: 2 }).starts_with("Marker { generation: 2,")
    );
    assert!(m(RestoreError::ListingIncomplete { generation: 2 }).starts_with("Sink(Transient"));
    assert!(
        m(RestoreError::Plan(PlanError::GenerationsExhausted))
            .starts_with("RestoreFailed { file_id: 0")
    );
    let invalid = std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "the directory holds a restore of the other mode",
    );
    assert!(m(RestoreError::Io(invalid)).starts_with("RestoreFailed { file_id: 0"));
    let full = std::io::Error::new(std::io::ErrorKind::StorageFull, "full");
    assert!(m(RestoreError::Io(full)).starts_with("Io { op: \"restore\""));
}

/// Q-8570: a restore record is never rebuilt (`RebuildError::RestoreRecord`), so the writer's open refuses the
/// store as corrupt and leaves the manifest as found.
#[test]
fn a_corrupt_restore_record_is_not_rebuilt_and_the_open_is_refused() {
    let r = rig();
    let sink = Arc::new(mem_with(&objects(3)));
    sink.remove(&Keys::new(ID).file(&source(ID, 3, false).segments[1].0, 0));
    go(sink, &r, PlanMode::Full).unwrap();
    let path = Path::new(DIR).join(kvik_files::MANIFEST);
    let bytes = r.fs.read(&path).unwrap();
    let id = kvik_log::header::FileHeader::decode(&bytes)
        .unwrap()
        .store_id;
    let img = kvik_files::image::read(&bytes, &id).unwrap();
    assert_eq!(
        img.records[0].record.body.record_type(),
        kvik_files::record::record_type::RESTORE
    );
    assert!(
        img.records.len() > 1,
        "a valid record follows the restore record"
    );
    r.fs.poke(&path, img.records[0].offset as usize + 20, b"\xff\xff");
    let damaged = r.fs.read(&path).unwrap();
    assert!(kvik_files::image::read(&damaged, &id).unwrap().is_corrupt());
    assert!(matches!(
        crate::durable::manifest::rebuild_if_corrupt(&r.fs, Path::new(DIR), id, 1),
        Err(OpenError::Corrupt { .. })
    ));
    assert_eq!(r.fs.read(&path).unwrap(), damaged);
    assert!(r.fs.read(&Path::new(DIR).join(MANIFEST_NEW)).is_none());
}

// Q-9011: `restore::state` answers "no restore" for this manifest; the refusal is the log reader's own read of it.
#[test]
fn a_reader_apart_from_a_writer_is_refused_a_damaged_restore_record_by_the_log_readers_own_manifest_read()
 {
    let r = rig();
    go(Arc::new(mem_with(&objects(3))), &r, PlanMode::Full).unwrap();
    let path = Path::new(DIR).join(kvik_files::MANIFEST);
    let bytes = r.fs.read(&path).unwrap();
    let id = kvik_log::header::FileHeader::decode(&bytes)
        .unwrap()
        .store_id;
    let img = kvik_files::image::read(&bytes, &id).unwrap();
    r.fs.poke(&path, img.records[0].offset as usize + 20, b"\xff\xff");
    let opened = crate::durable::reader::DurableReader::open(
        Path::new(DIR),
        &r.env,
        Duration::from_secs(60),
        Duration::from_secs(60),
    );
    assert!(
        matches!(opened, Err(OpenError::Corrupt { .. })),
        "{:?}",
        opened.err()
    );
}

/// A file system whose first directory listing fails.
#[derive(Debug)]
struct ListingFailsOnce {
    inner: Arc<dyn kvik_log::fs::Fs>,
    armed: std::sync::atomic::AtomicBool,
}

impl kvik_log::fs::Fs for ListingFailsOnce {
    fn open(
        &self,
        path: &Path,
        mode: kvik_log::fs::OpenMode,
    ) -> std::io::Result<Box<dyn kvik_log::fs::FsFile>> {
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<kvik_log::fs::DirEntry>> {
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other("listing failed once"));
        }
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<kvik_log::fs::Space> {
        self.inner.space(path)
    }
}

#[test]
fn a_reader_apart_from_a_writer_refuses_when_reading_the_restore_record_fails_once() {
    let r = rig();
    go(Arc::new(mem_with(&objects(3))), &r, PlanMode::Full).unwrap();
    let mut env = r.env.clone();
    env.fs = Arc::new(ListingFailsOnce {
        inner: r.env.fs.clone(),
        armed: std::sync::atomic::AtomicBool::new(true),
    });
    let opened = crate::durable::reader::DurableReader::open(
        Path::new(DIR),
        &env,
        Duration::from_secs(60),
        Duration::from_secs(60),
    );
    assert!(
        matches!(opened, Err(OpenError::Io { .. })),
        "{:?}",
        opened.err()
    );
}
