//! `kvik restore` on an in-memory bucket (restore-83 §2.5, Q-10262): its outcomes and exit statuses.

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
    let mut f = Fixture::new();
    f.shut();
    let id = f.store_id();
    // The chunk job's manifest writer lists sealed segments, which is what a backup uploads; no run is ever full, so
    // nothing is compacted (a compacted file is not uploaded yet).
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
    block_on(d.probe()).unwrap();
    for _ in 0..10_000 {
        match block_on(d.step(Duration::from_secs(1))) {
            Step::Progress => {}
            Step::Idle => {
                write(&f, "key", &KEY);
                return (f, sink);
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
