//! `kvik restore` on an in-memory bucket (Q-10262): its outcomes and exit statuses.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Fixture, block_on};
use kvik::env::{Fs, OpenMode};
use kvik::{BackupError, SinkError};
use kvik_backup::LocalStore;
use kvik_backup::envelope::ChunkedXChaCha;
use kvik_backup::fake::{DirectPort, MemSink};
use kvik_backup::keys::Keys;
use kvik_backup::upload::{BackupDriver, Step, UploadConfig, Uploader};
use kvik_files::appender::{Appender, Opened};

const KEY: [u8; 32] = [7; 32];
const DST: &str = "restored";

/// A shut fixture store with its log sealed, and a bucket holding its sealed segments and records.
fn bucket() -> (Fixture, Arc<MemSink>) {
    (0..50)
        .find_map(|_| try_bucket())
        .expect("every attempt compacted before the store shut")
}

/// `None` when the chunk job compacted a segment first.
fn try_bucket() -> Option<(Fixture, Arc<MemSink>)> {
    let mut f = Fixture::new();
    f.shut();
    let id = f.store_id();
    // The chunk job's manifest writer lists sealed segments, which is what a backup uploads; it may compact a listed
    // segment before the store shuts whatever `run_bytes` is, and a compacted file is not uploaded yet.
    let mut config = kvik::StoreConfig::new(&f.dir, "Etc/UTC")
        .compaction(
            kvik::CompactionConfig::default()
                .enabled(true)
                .run_bytes(u64::MAX),
        )
        .env(f.env.clone());
    config.log.seal_interval = Duration::from_millis(20);
    f.store = Some(block_on(kvik::Store::open(config)).unwrap());
    let listed = |f: &Fixture| {
        let b = f.fs.read(&f.dir.join("MANIFEST")).unwrap();
        let m = kvik_log::manifest::read_manifest(&b, &id).unwrap();
        kvik_log::manifest::listed_segments(&b, &m).len()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while listed(&f) == 0 {
        assert!(Instant::now() < deadline, "no segment was listed");
        f.clock.advance(Duration::from_secs(1));
        let r = kvik::Reading::new(f.ids[0], f.at(0), kvik::Value::F64(1.0));
        f.emit(&[r]);
        let s = f.store.as_ref().unwrap();
        s.tick().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    f.shut();
    let sink = Arc::new(MemSink::new());
    let fs: Arc<dyn Fs> = Arc::new(f.fs.clone());
    let Opened::Ready(app) = Appender::open(&*fs, &f.dir, id, 0).unwrap() else {
        panic!("the manifest does not open");
    };
    let local = LocalStore {
        fs,
        dir: f.dir.clone(),
    };
    let wall = f.clock.wall().0;
    let mut d = Uploader::new(
        sink.clone(),
        ChunkedXChaCha::new(KEY, id),
        Keys::new(id),
        local.clone(),
        DirectPort::new(*app, local, id, wall),
        UploadConfig {
            max_object: 1 << 30,
            retry_first: Duration::from_secs(1),
            retry_max: Duration::from_secs(60),
        },
    );
    let mut nonce = 0;
    block_on(d.probe(&mut || {
        nonce += 1;
        nonce
    }))
    .unwrap();
    for _ in 0..10_000 {
        match block_on(d.step(Duration::from_secs(1))) {
            Step::Progress => {}
            Step::Idle => {
                write(&f, "key", &KEY);
                return Some((f, sink));
            }
            Step::Failed(kvik_backup::upload::UploadError::Io(e))
                if e.kind() == std::io::ErrorKind::Unsupported =>
            {
                return None;
            }
            s => panic!("{s:?}"),
        }
    }
    panic!("the upload does not end");
}

fn write(f: &Fixture, name: &str, bytes: &[u8]) {
    let file = f.fs.open(Path::new(name), OpenMode::CreateNew).unwrap();
    file.write_at(bytes, 0).unwrap();
    file.sync_all().unwrap();
}

fn restore(f: &Fixture, args: &str, sink: Arc<MemSink>) -> Result<String, kvik_cli::Error> {
    let v: Vec<String> = args.split_whitespace().map(String::from).collect();
    let a = kvik_cli::Args::parse(&v, None)?;
    let mut out = Vec::new();
    kvik_cli::restore::run(&a, sink, &f.env, &mut out)?;
    Ok(String::from_utf8(out).unwrap())
}

fn series_in(f: &Fixture, dir: &str) -> String {
    f.run(&format!("series --store {dir}")).unwrap()
}

#[test]
fn a_drill_exits_0_and_its_directory_serves_the_source_series() {
    let (f, sink) = bucket();
    let out = restore(
        &f,
        &format!("restore --store {DST} --bucket mem --key-file key --drill"),
        sink,
    )
    .unwrap();
    assert!(
        out.starts_with("drill of restored done: restored end "),
        "{out}"
    );
    let got = series_in(&f, DST);
    assert!(got.contains("site/meter/power"), "{got}");
    let config = kvik::StoreConfig::new(DST, "Etc/UTC").env(f.env.clone());
    let s = block_on(kvik::Store::open(config)).unwrap();
    assert!(s.stats().restore.report.unwrap().drill);
}

#[test]
fn a_full_restore_exits_0_and_opens_as_a_writer() {
    let (f, sink) = bucket();
    let out = restore(
        &f,
        &format!("restore --store {DST} --bucket mem --key-file key"),
        sink,
    )
    .unwrap();
    assert!(out.starts_with("restore of restored done"), "{out}");
    let config = kvik::StoreConfig::new(DST, "Etc/UTC").env(f.env.clone());
    let s = block_on(kvik::Store::open(config)).unwrap();
    let report = s.stats().restore.report.unwrap();
    assert!(!report.drill && report.generation >= 1);
}

/// The lines `args` prints before `next:`, and the report of the store it leaves in `dir`.
fn said(
    f: &Fixture,
    dir: &str,
    mode: &str,
    sink: Arc<MemSink>,
) -> (Vec<String>, kvik::RestoreReport) {
    let args = format!("restore --store {dir} --bucket mem --key-file key {mode}");
    let out = restore(f, &args, sink).unwrap();
    let config = kvik::StoreConfig::new(dir, "Etc/UTC").env(f.env.clone());
    let s = block_on(kvik::Store::open(config)).unwrap();
    let report = s.stats().restore.report.unwrap();
    let mut lines: Vec<String> = out.lines().map(String::from).collect();
    assert_eq!(
        lines.pop().unwrap(),
        format!("next: kvik verify --store {dir}")
    );
    (lines, report)
}

fn the_last(sink: &MemSink, prefix: &str) -> String {
    let all = sink.objects();
    all.keys().rfind(|k| k.starts_with(prefix)).unwrap().clone()
}

/// Q-13038.
#[test]
fn a_restore_prints_its_end_its_generations_and_the_time_of_the_last_fact() {
    let (f, sink) = bucket();
    for (dir, mode, what) in [("drilled", "--drill", "drill"), ("full", "", "restore")] {
        let (lines, r) = said(&f, dir, mode, sink.clone());
        let time = jiff::Timestamp::from_nanosecond(r.last_commit.unwrap().0.into()).unwrap();
        let end = r.restored_end;
        assert_eq!(
            lines,
            [
                format!(
                    "{what} of {dir} done: restored end {}:{}",
                    end.generation, end.sequence
                ),
                "read generation 0, restored into generation 1".into(),
                format!("last fact committed at {time}: check that this is the time you expect"),
            ]
        );
    }
}

/// Q-13038.
#[test]
fn a_restore_prints_what_it_passed_over_and_left_out() {
    let (f, sink) = bucket();
    let keys = Keys::new(f.store_id());
    let mut n = 0;
    let mut extra = || {
        n += 1;
        let (lines, _) = said(&f, &format!("drill-{n}"), "--drill", sink.clone());
        lines[3..].to_vec()
    };
    assert_eq!(extra(), Vec::<String>::new());
    let marker = the_last(&sink, &keys.markers_prefix(0));
    let sequence = u64::from_str_radix(marker.rsplit('/').next().unwrap(), 16).unwrap();
    sink.set(&marker, b"x");
    let passed = format!(
        "generation 0: the latest 1 last-uploaded markers could not be read, marker {} was checked: facts after it \
         may be missing",
        sequence - 1
    );
    assert_eq!(extra(), [passed.as_str()]);
    let segment = sink.objects()[&the_last(&sink, &keys.log_prefix(0))].clone();
    let other = format!("{}{:016x}.kvl", keys.log_prefix(0), 0xffff);
    sink.set(&other, &segment);
    let unnamed = "files in the bucket that no record names, left out: 1";
    assert_eq!(extra(), [passed.as_str(), unnamed]);
    said(&f, "full", "", sink.clone());
    // The record holds both findings; every reader of the manifest takes it, before and after a
    // writer opened the store.
    f.run("verify --store full").unwrap();
    let open = || {
        let config = kvik::StoreConfig::new("full", "Etc/UTC").env(f.env.clone());
        block_on(kvik::Store::open(config)).unwrap()
    };
    block_on(open().shutdown()).unwrap();
    f.run("verify --store full").unwrap();
    let r = open().stats().restore.report.unwrap();
    assert_eq!((r.unnamed_files, r.marker_fallback.is_some()), (1, true));
    for k in sink.objects().keys() {
        if k.starts_with(&keys.records_prefix(1)) || k.starts_with(&keys.markers_prefix(1)) {
            sink.remove(k);
        }
    }
    let claimed = "claimed generations without records passed over: 1";
    assert_eq!(extra(), [claimed, passed.as_str(), unnamed]);
}

#[test]
fn an_empty_bucket_exits_1_with_no_store() {
    let (f, _) = bucket();
    let e = restore(
        &f,
        &format!("restore --store {DST} --bucket mem --key-file key --drill"),
        Arc::new(MemSink::new()),
    )
    .unwrap_err();
    assert!(
        matches!(e, kvik_cli::Error::Restore(BackupError::NoStore)),
        "{e}"
    );
    assert_eq!(e.exit_code(), 1);
}

#[test]
fn a_bucket_of_two_stores_restores_the_one_store_id_names() {
    let (f, sink) = bucket();
    sink.set(&Keys::new([0; 16]).store(), b"x");
    let args = format!("restore --store {DST} --bucket mem --key-file key --drill");
    let e = restore(&f, &args, sink.clone()).unwrap_err();
    let id: String = f.store_id().iter().map(|b| format!("{b:02x}")).collect();
    let text = e.to_string();
    assert!(text.contains(&id) && text.contains("--store-id"), "{text}");
    let out = restore(&f, &format!("{args} --store-id {id}"), sink).unwrap();
    assert!(out.starts_with("drill of restored done"), "{out}");
    assert!(series_in(&f, DST).contains("site/meter/power"));
}

#[test]
fn a_wrong_key_exits_1() {
    let (f, sink) = bucket();
    write(&f, "other", &[9; 32]);
    let e = restore(
        &f,
        &format!("restore --store {DST} --bucket mem --key-file other --drill"),
        sink,
    )
    .unwrap_err();
    assert!(
        matches!(e, kvik_cli::Error::Restore(BackupError::WrongKey)),
        "{e}"
    );
    assert_eq!(e.exit_code(), 1);
}

#[test]
fn a_directory_holding_a_store_exits_1_not_empty() {
    let (f, sink) = bucket();
    let e = restore(
        &f,
        "restore --store store --bucket mem --key-file key --drill",
        sink,
    )
    .unwrap_err();
    assert!(
        matches!(e, kvik_cli::Error::Restore(BackupError::NotEmpty)),
        "{e}"
    );
    assert_eq!(e.exit_code(), 1);
}

#[test]
fn a_restore_of_an_open_drill_exits_75_locked() {
    let (f, sink) = bucket();
    let args = format!("restore --store {DST} --bucket mem --key-file key --drill");
    restore(&f, &args, sink.clone()).unwrap();
    let config = kvik::StoreConfig::new(DST, "Etc/UTC").env(f.env.clone());
    let open = block_on(kvik::Store::open(config)).unwrap();
    let e = restore(&f, &args, sink).unwrap_err();
    assert!(
        matches!(e, kvik_cli::Error::Restore(BackupError::Locked)),
        "{e}"
    );
    assert_eq!(e.exit_code(), kvik_cli::EXIT_TEMPFAIL);
    let text = e.to_string();
    assert!(text.contains("if it is another restore, wait"), "{text}");
    assert!(
        text.contains("a store in use, leave it and give --store another directory"),
        "{text}"
    );
    drop(open);
}

#[test]
fn a_transient_sink_failure_exits_75_and_a_lasting_one_1() {
    let transient = kvik_cli::Error::Restore(BackupError::Sink(SinkError::Transient {
        reason: "x".into(),
    }));
    assert_eq!(transient.exit_code(), kvik_cli::EXIT_TEMPFAIL);
    let failed =
        kvik_cli::Error::Restore(BackupError::Sink(SinkError::Failed { reason: "x".into() }));
    assert_eq!(failed.exit_code(), 1);
}

#[test]
fn a_key_file_in_hexadecimal_is_the_same_key() {
    let (f, sink) = bucket();
    let hex: String = KEY.iter().map(|b| format!("{b:02x}")).collect();
    write(&f, "hex", format!("{hex}\n").as_bytes());
    restore(
        &f,
        &format!("restore --store {DST} --bucket mem --key-file hex --drill"),
        sink,
    )
    .unwrap();
}

#[test]
fn a_key_file_of_the_wrong_length_exits_2() {
    let (f, sink) = bucket();
    write(&f, "short", &[7; 31]);
    let e = restore(
        &f,
        &format!("restore --store {DST} --bucket mem --key-file short"),
        sink.clone(),
    )
    .unwrap_err();
    assert!(matches!(e, kvik_cli::Error::Usage(_)), "{e}");
    assert_eq!(e.exit_code(), 2);
    let e = restore(
        &f,
        &format!("restore --store {DST} --bucket mem --key-file missing"),
        sink,
    )
    .unwrap_err();
    assert_eq!(e.exit_code(), 2, "{e}");
    let plus: String = std::iter::repeat_n("+7", 32).collect();
    write(&f, "plus", plus.as_bytes());
    let e = restore(
        &f,
        &format!("restore --store {DST} --bucket mem --key-file plus"),
        Arc::new(MemSink::new()),
    )
    .unwrap_err();
    assert_eq!(e.exit_code(), 2, "{e}");
    assert!(f.fs.paths().iter().all(|p| !p.starts_with(DST)));
}

#[test]
fn restore_without_a_bucket_or_key_or_with_a_pattern_exits_2() {
    let f = Fixture::new();
    for args in [
        "restore --store d --key-file key",
        "restore --store d --bucket mem",
        "restore --store d --bucket mem --key-file key site/x",
        "series --drill",
        "health --bucket mem",
    ] {
        let e = f.run(args).unwrap_err();
        assert!(matches!(e, kvik_cli::Error::Usage(_)), "{args}: {e}");
        assert_eq!(e.exit_code(), 2, "{args}");
    }
}

/// `f`'s environment on the system file system, and a fresh directory under the target's temporary directory.
fn on_system_fs(f: &Fixture, name: &str) -> (kvik::env::Env, std::path::PathBuf) {
    let mut env = f.env.clone();
    env.fs = kvik::env::Env::system().fs;
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("restore-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    (env, dir)
}

fn restore_on_system_fs(
    name: &str,
    mode: kvik::RestoreMode,
) -> (Fixture, kvik::env::Env, std::path::PathBuf) {
    let (f, sink) = bucket();
    let (env, dir) = on_system_fs(&f, name);
    block_on(kvik::Store::restore_in(
        dir.clone(),
        sink,
        kvik::Encryption::Key(KEY),
        mode,
        env.clone(),
    ))
    .unwrap();
    (f, env, dir)
}

#[cfg(unix)]
#[test]
fn a_key_file_that_is_a_link_is_read() {
    let (f, sink) = bucket();
    let (env, dir) = on_system_fs(&f, "linked-key");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("key"), KEY).unwrap();
    std::os::unix::fs::symlink("key", dir.join("link")).unwrap();
    let args = [
        "restore",
        "--store",
        dir.join("store").to_str().unwrap(),
        "--bucket",
        "mem",
        "--key-file",
        dir.join("link").to_str().unwrap(),
    ]
    .map(String::from);
    let args = kvik_cli::Args::parse(&args, None).unwrap();
    kvik_cli::restore::run(&args, sink, &env, &mut Vec::new()).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn every_file_of_a_restored_store_is_private() {
    use std::os::unix::fs::PermissionsExt;
    fn check(p: &Path) {
        let m = std::fs::metadata(p).unwrap();
        let want = if m.is_dir() { 0o700 } else { 0o600 };
        let mode = m.permissions().mode() & 0o777;
        assert_eq!(mode, want, "{} is {mode:o}", p.display());
        if m.is_dir() {
            for e in std::fs::read_dir(p).unwrap() {
                check(&e.unwrap().path());
            }
        }
    }
    let (_, _, dir) = restore_on_system_fs("private", kvik::RestoreMode::Full);
    assert!(std::fs::read_dir(dir.join("log")).unwrap().count() > 0);
    check(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Q-11530: a drill's directory on a file system with real directories opens and serves reads.
#[test]
fn a_drill_on_the_system_file_system_opens_and_serves_reads() {
    let (f, env, dir) = restore_on_system_fs("drill", kvik::RestoreMode::Drill);
    let config = kvik::StoreConfig::new(&dir, "Etc/UTC").env(env.clone());
    let s = block_on(kvik::Store::open(config)).unwrap();
    assert!(s.stats().restore.report.unwrap().drill);
    s.reader().snapshot().unwrap();
    let got = f
        .run_in(&format!("series --store {}", dir.display()), env)
        .unwrap();
    assert!(got.contains("site/meter/power"), "{got}");
    drop(s);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Q-11530: a full restore's directory on a file system with real directories opens as a writer, serves its own
/// reader and another process's, and holds the query slot files.
#[test]
fn a_full_restore_on_the_system_file_system_opens_and_serves_readers() {
    let (f, env, dir) = restore_on_system_fs("full", kvik::RestoreMode::Full);
    let config = kvik::StoreConfig::new(&dir, "Etc/UTC").env(env.clone());
    let s = block_on(kvik::Store::open(config)).unwrap();
    assert!(!s.stats().restore.report.unwrap().drill);
    s.reader().snapshot().unwrap();
    kvik::Reader::open(kvik::ReaderConfig::new(&dir).env(env.clone())).unwrap();
    let slots = std::fs::read_dir(dir.join("leases")).unwrap();
    assert!(
        slots
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("slot-"))
    );
    let got = f
        .run_in(&format!("series --store {}", dir.display()), env)
        .unwrap();
    assert!(got.contains("site/meter/power"), "{got}");
    drop(s);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A file system that refuses to create any file `refuse` matches, as a restore stopped at that write leaves it.
#[derive(Debug)]
struct Refusing {
    inner: Arc<dyn Fs>,
    refuse: fn(&Path) -> bool,
}

impl Fs for Refusing {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn kvik::env::FsFile>> {
        if mode != OpenMode::Read && (self.refuse)(path) {
            return Err(std::io::Error::other("refused"));
        }
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<kvik::env::DirEntry>> {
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

/// Q-11532: a full restore stopped before its `STORE` opens as `RestoreUnfinished` with or without
/// `create_if_missing`, its `MANIFEST` untouched, and a second restore finishes it.
#[test]
fn a_full_restore_stopped_before_its_store_file_is_unfinished_not_a_new_store() {
    let refuse: fn(&Path) -> bool = |p| p.file_name().is_some_and(|n| n == "STORE.tmp");
    let (f, sink) = bucket();
    let (env, dir) = on_system_fs(&f, "stopped");
    let mut stopping = env.clone();
    stopping.fs = Arc::new(Refusing {
        inner: env.fs.clone(),
        refuse,
    });
    let full = |env: kvik::env::Env| {
        block_on(kvik::Store::restore_in(
            dir.clone(),
            sink.clone(),
            kvik::Encryption::Key(KEY),
            kvik::RestoreMode::Full,
            env,
        ))
    };
    full(stopping).unwrap_err();
    assert!(!dir.join("STORE").exists());
    let manifest = std::fs::read(dir.join("MANIFEST")).unwrap();
    let held = kvik_log::store::lock_dir(&*env.fs, &dir).unwrap();
    let config = kvik::StoreConfig::new(&dir, "Etc/UTC").env(env.clone());
    let got = block_on(kvik::Store::open(config)).map(|_| ());
    assert!(matches!(got, Err(kvik::OpenError::Locked)), "{got:?}");
    drop(held);
    for create in [false, true] {
        let config = kvik::StoreConfig::new(&dir, "Etc/UTC")
            .create_if_missing(create)
            .env(env.clone());
        let got = block_on(kvik::Store::open(config)).map(|_| ());
        assert!(
            matches!(got, Err(kvik::OpenError::RestoreUnfinished { .. })),
            "create_if_missing {create}: {got:?}"
        );
        assert_eq!(std::fs::read(dir.join("MANIFEST")).unwrap(), manifest);
    }
    full(env.clone()).unwrap();
    let s = block_on(kvik::Store::open(
        kvik::StoreConfig::new(&dir, "Etc/UTC").env(env),
    ))
    .unwrap();
    assert!(s.stats().restore.report.unwrap().generation >= 1);
    s.reader().snapshot().unwrap();
    drop(s);
    std::fs::remove_dir_all(&dir).unwrap();
}
