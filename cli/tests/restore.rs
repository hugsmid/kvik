//! `kvik restore` on an in-memory bucket (restore-83 §2.5, Q-10262): its outcomes and exit statuses.

#[path = "common/bucket.rs"]
mod bucket_support;
mod common;

use std::path::Path;
use std::sync::Arc;

use bucket_support::{KEY, bucket, write};
use common::{Fixture, block_on};
use kvik::env::{Fs, OpenMode};
use kvik::{BackupError, SinkError};
use kvik_backup::fake::MemSink;

const DST: &str = "restored";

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
    assert!(s.stats().restore.drill);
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
    assert!(!s.stats().restore.drill && s.stats().restore.generation >= 1);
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

#[test]
fn the_binary_refuses_restore_with_exit_2_as_it_has_no_sink() {
    let f = Fixture::new();
    let e = f
        .run("restore --store d --bucket mem --key-file key --drill")
        .unwrap_err();
    assert!(matches!(e, kvik_cli::Error::Usage(_)), "{e}");
    assert_eq!(e.exit_code(), 2);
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

/// Q-11530: a drill's directory on a file system with real directories opens and serves reads.
#[test]
fn a_drill_on_the_system_file_system_opens_and_serves_reads() {
    let (f, env, dir) = restore_on_system_fs("drill", kvik::RestoreMode::Drill);
    let config = kvik::StoreConfig::new(&dir, "Etc/UTC").env(env.clone());
    let s = block_on(kvik::Store::open(config)).unwrap();
    assert!(s.stats().restore.drill);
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
    assert!(!s.stats().restore.drill);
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
    assert!(s.stats().restore.generation >= 1);
    s.reader().snapshot().unwrap();
    drop(s);
    std::fs::remove_dir_all(&dir).unwrap();
}
