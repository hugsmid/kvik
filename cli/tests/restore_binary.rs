//! `kvik restore` as a process of its own, against a fake bucket served over HTTP on the loopback interface.

mod common;
#[path = "../../sink/tests/support/server.rs"]
mod server;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Refusing, block_on, listed};
use kvik::env::Env;
use kvik::{
    BackupSink, Encryption, Kind, OpenError, Outcome, Reading, SeriesSpec, Store, StoreConfig,
    Timestamp, Value, ValueType,
};
use kvik_sink::S3Sink;
use kvik_sink::fake::{Checksums, FAKE_BUCKET, FAKE_REGION, FakeBucket, FakeOp, fake_credentials};
use server::{Mode, serve};
use sha2::Digest;

const KEY: [u8; 32] = [7; 32];
const SERIES: &str = "site/meter/power";
const ID: &str = "AWS_ACCESS_KEY_ID";
const SECRET: &str = "AWS_SECRET_ACCESS_KEY";
const TOKEN: &str = "AWS_SESSION_TOKEN";
/// Every variable the tool reads.
const VARS: [&str; 8] = [
    "KVIK_STORE",
    ID,
    SECRET,
    TOKEN,
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "AWS_ENDPOINT_URL_S3",
    "AWS_ENDPOINT_URL",
];

/// A session token longer than the server text the sink keeps.
fn token() -> String {
    format!("hushtoken{}", "0123456789".repeat(40))
}

/// A directory of the test's own, removed when it ends.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("restore-binary-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("key"), KEY).unwrap();
        Dir(dir)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Ran {
    code: i32,
    out: String,
    err: String,
}

/// Runs the tool with `vars` alone of the variables it reads; its output must hold no secret, whole or cut off.
fn kvik(args: &[&str], vars: &[(&str, &str)]) -> Ran {
    kvik_in(Path::new("."), args, vars)
}

/// [`kvik`] with `cwd` as its working directory.
fn kvik_in(cwd: &Path, args: &[&str], vars: &[(&str, &str)]) -> Ran {
    let mut c = Command::new(env!("CARGO_BIN_EXE_kvik"));
    c.current_dir(cwd);
    for name in VARS {
        c.env_remove(name);
    }
    let o = c.args(args).envs(vars.iter().copied()).output().unwrap();
    let ran = Ran {
        code: o.status.code().expect("an exit status"),
        out: String::from_utf8(o.stdout).unwrap(),
        err: String::from_utf8(o.stderr).unwrap(),
    };
    for (_, v) in vars.iter().filter(|(k, _)| [SECRET, TOKEN].contains(k)) {
        let shown = v.get(..8).unwrap_or(v);
        for text in [&ran.out, &ran.err] {
            assert!(shown.is_empty() || !text.contains(shown), "{text}");
        }
    }
    ran
}

/// A restore into `store` of `dir`, from the server on `port`.
struct Restore<'a> {
    dir: &'a Dir,
    store: PathBuf,
    port: u16,
    bucket: &'a str,
    key: &'a str,
    drill: bool,
    vars: Vec<(&'a str, String)>,
}

impl<'a> Restore<'a> {
    fn drill(dir: &'a Dir, port: u16) -> Restore<'a> {
        let c = fake_credentials();
        Restore {
            dir,
            store: dir.join("restored"),
            port,
            bucket: FAKE_BUCKET,
            key: "key",
            drill: true,
            vars: vec![
                (ID, c.access_key_id),
                (SECRET, c.secret_access_key),
                (TOKEN, token()),
            ],
        }
    }

    fn set(mut self, name: &'a str, value: &str) -> Restore<'a> {
        self.vars.push((name, value.to_owned()));
        self
    }

    fn run(&self) -> Ran {
        self.run_in(Path::new("."))
    }

    fn run_in(&self, cwd: &Path) -> Ran {
        let key = self.dir.join(self.key);
        let endpoint = format!("http://127.0.0.1:{}", self.port);
        let mut args = vec!["restore", "--store", self.store.to_str().unwrap()];
        args.extend(["--bucket", self.bucket, "--region", FAKE_REGION]);
        args.extend(["--endpoint", &endpoint, "--key-file", key.to_str().unwrap()]);
        if self.drill {
            args.push("--drill");
        }
        let vars: Vec<_> = self.vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
        kvik_in(cwd, &args, &vars)
    }
}

/// The rows of every fact, without the lines that name their source files.
fn rows(store: &Path) -> String {
    let store = store.to_str().unwrap();
    let mut args = vec!["range", "--store", store, SERIES, "--format", "csv"];
    args.extend(["--from", "2026-01-01T00:00:00Z"]);
    args.extend(["--to", "2026-01-02T00:00:00Z"]);
    let r = kvik(&args, &[]);
    assert_eq!(r.code, 0, "{}", r.err);
    let rows: Vec<&str> = r.out.lines().filter(|l| !l.starts_with("# ")).collect();
    assert_eq!(rows.len(), 201, "a header and 200 facts");
    rows.join("\n")
}

/// Writes 200 readings to a store in `dir`, backs it up to `bucket` over HTTP and deletes it; returns the server's
/// port and the store's rows. Two segments hold 100 readings each, the first with the definitions too, and a third a
/// reading of another series. The bucket's records name all three, and it holds no compacted file.
fn backed_up(dir: &Dir, bucket: &FakeBucket) -> (u16, String) {
    let port = serve(bucket.clone(), Mode::Serve);
    let source = dir.join("source");
    let deadline = Instant::now() + Duration::from_secs(60);
    let wait = |what: &str| {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    };
    let open = |seal: Option<Duration>| {
        let mut env = Env::system();
        env.fs = Refusing::compacted_files(env.fs);
        let mut config = StoreConfig::new(&source, "Etc/UTC")
            .create_if_missing(true)
            .compaction(kvik::CompactionConfig::default().enabled(true))
            .env(env);
        config.log.segment_size = 16 << 20;
        if let Some(d) = seal {
            config.log.seal_interval = d;
        }
        loop {
            match block_on(Store::open(config.clone())) {
                Ok(store) => return store,
                // A process another test starts holds a copy of the lock file's descriptor from its fork to its exec.
                Err(OpenError::Locked) => wait("the store stayed locked"),
                Err(e) => panic!("{e}"),
            }
        }
    };
    let emit = |store: &Store, id, range: std::ops::Range<i64>| {
        let batch: Vec<Reading> = range
            .map(|i| {
                let t = Timestamp(common::T0 + i * common::S);
                Reading::new(id, t, Value::F64(i as f64 / 4.0))
            })
            .collect();
        let ack = block_on(store.emit(&batch)).unwrap();
        match ack.outcomes.last() {
            Some(Outcome::Recorded { position, .. }) => *position,
            other => panic!("{other:?}"),
        }
    };
    // The default seal interval is minutes: the definitions and the first readings stay in one segment.
    let store = open(None);
    let define = |name: &str| {
        let kind = Kind::Gauge {
            value: ValueType::F64,
        };
        block_on(store.define_series(SeriesSpec::new(name, kind, "W"))).unwrap()
    };
    let (id, after) = (define(SERIES), define("site/meter/after"));
    emit(&store, id, 0..100);
    block_on(store.shutdown()).unwrap();
    drop(store);
    let store = open(Some(Duration::from_millis(100)));
    let fs = Env::system().fs;
    let await_listed = |n: usize| {
        while listed(&*fs, &source) < n {
            wait("a segment was not listed");
        }
    };
    await_listed(1);
    let last = emit(&store, id, 100..200);
    await_listed(2);
    // The last record goes up only once a later one is written (Q-10521), and a segment is restored only with its
    // copy record: this segment's records follow those of the readings.
    emit(&store, after, 0..1);
    // Before the attach, so that every listing goes up before the first copy record.
    await_listed(3);
    let mut config = bucket.config().with_plain_http(false);
    config.endpoint = format!("http://127.0.0.1:{port}");
    let sink = S3Sink::new(config).unwrap();
    block_on(store.attach_backup(sink, Encryption::Key(KEY))).unwrap();
    while store.stats().backup.backed_up_through < Some(last) {
        wait("the readings were not uploaded");
    }
    block_on(store.shutdown()).unwrap();
    drop(store);
    let rows = rows(&source);
    std::fs::remove_dir_all(&source).unwrap();
    (port, rows)
}

/// The restored store verifies and holds the source's rows.
fn check(dir: &Dir, ran: &Ran, what: &str, source: &str) {
    assert_eq!(ran.code, 0, "{}", ran.err);
    let store = dir.join("restored");
    let next = format!("next: kvik verify --store {}", store.display());
    let lines: Vec<&str> = ran.out.lines().collect();
    assert!(lines[0].starts_with(what), "{}", ran.out);
    assert_eq!(lines[1], "read generation 0, restored into generation 1");
    assert!(
        lines[2].starts_with("last fact committed at 2"),
        "{}",
        ran.out
    );
    assert_eq!(lines[3..], [next]);
    let v = kvik(&["verify", "--store", store.to_str().unwrap()], &[]);
    assert_eq!(v.code, 0, "{}{}", v.out, v.err);
    assert_eq!(rows(&store), source);
}

#[test]
fn a_full_restore_by_the_binary_brings_back_a_deleted_store_and_verifies() {
    let (dir, bucket) = (Dir::new("full"), FakeBucket::new());
    let (port, source) = backed_up(&dir, &bucket);
    let restore = Restore {
        drill: false,
        ..Restore::drill(&dir, port)
    };
    check(&dir, &restore.run(), "restore of ", &source);
    let store = block_on(Store::open(StoreConfig::new(
        dir.join("restored"),
        "Etc/UTC",
    )))
    .unwrap();
    let r = store.stats().restore.report.unwrap();
    assert!(!r.drill && r.generation >= 1, "{r:?}");
    block_on(store.shutdown()).unwrap();
}

#[test]
fn a_drill_by_the_binary_verifies_and_leaves_the_bucket_unchanged() {
    let (dir, bucket) = (Dir::new("drill"), FakeBucket::new());
    let (port, source) = backed_up(&dir, &bucket);
    let before = (bucket.keys(), bucket.count(FakeOp::Put));
    let ran = Restore::drill(&dir, port).run();
    check(&dir, &ran, "drill of ", &source);
    assert_eq!((bucket.keys(), bucket.count(FakeOp::Put)), before);
}

/// As a shell leaves the line when the variable that held the value is unset.
#[test]
fn a_drill_whose_option_lost_its_value_exits_2_and_sends_no_request() {
    let (dir, bucket) = (Dir::new("lost-value"), FakeBucket::new());
    let (port, _) = backed_up(&dir, &bucket);
    let before = (bucket.keys(), bucket.count(FakeOp::Any));
    let puts = bucket.count(FakeOp::Put);
    let (store, key) = (dir.join("restored"), dir.join("key"));
    let endpoint = format!("http://127.0.0.1:{port}");
    let options = [
        ("--store", store.to_str().unwrap()),
        ("--bucket", FAKE_BUCKET),
        ("--region", FAKE_REGION),
        ("--endpoint", &endpoint),
        ("--key-file", key.to_str().unwrap()),
    ];
    let c = fake_credentials();
    let vars = [(ID, &*c.access_key_id), (SECRET, &*c.secret_access_key)];
    for (lost, _) in options {
        for value in [None, Some("")] {
            let mut args = vec!["restore"];
            for (name, value) in options.iter().filter(|(name, _)| *name != lost) {
                args.extend([*name, *value]);
            }
            args.push(lost);
            args.extend(value);
            args.push("--drill");
            // A store a swallowed `--drill` names is made in the test's directory.
            let mut run = Command::new(env!("CARGO_BIN_EXE_kvik"));
            for name in VARS {
                run.env_remove(name);
            }
            let o = run.args(&args).envs(vars).current_dir(&dir.0).output();
            let o = o.unwrap();
            let err = String::from_utf8(o.stderr).unwrap();
            assert_eq!(o.status.code(), Some(2), "{args:?}: {err}");
            assert!(err.contains(&format!("{lost} needs a value")), "{err}");
            assert_eq!(bucket.count(FakeOp::Put) - puts, 0, "{args:?}");
            assert_eq!((bucket.keys(), bucket.count(FakeOp::Any)), before);
            assert!(!store.exists() && !dir.join("--drill").exists());
        }
    }
}

/// Puts other content under `key`, as no store does.
fn replace_object(bucket: &FakeBucket, port: u16, key: &str) {
    bucket.set_ignores_conditions(true);
    let mut config = bucket.config().with_plain_http(false);
    config.endpoint = format!("http://127.0.0.1:{port}");
    let bytes = b"not the segment that was uploaded".to_vec();
    let sha = <[u8; 32]>::from(sha2::Sha256::digest(&bytes));
    let sink = S3Sink::new(config).unwrap();
    block_on(sink.put(key, bytes.into(), sha)).unwrap();
    bucket.set_ignores_conditions(false);
}

/// `kvik verify` passes such a store, as the loss is recorded: only `restore` tells a drill from a good one.
#[test]
fn a_restore_or_drill_that_lost_a_segment_prints_the_range_and_exits_1_also_when_run_again() {
    for (drill, what) in [(true, "drill"), (false, "restore")] {
        let (dir, bucket) = (Dir::new(&format!("lost-{what}")), FakeBucket::new());
        let (port, _) = backed_up(&dir, &bucket);
        let log = bucket.keys().into_iter().find(|k| k.contains("/log/"));
        replace_object(&bucket, port, &log.unwrap());
        let restore = Restore {
            drill,
            ..Restore::drill(&dir, port)
        };
        let store = dir.join("restored");
        let first = restore.run();
        let again = restore.run();
        for ran in [&first, &again] {
            assert_eq!(ran.code, 1, "{}{}", ran.out, ran.err);
            let lines: Vec<&str> = ran.out.lines().collect();
            let head = format!("{what} of {} done with 1 range lost: ", store.display());
            assert!(lines[0].starts_with(&head), "{}", ran.out);
            assert!(lines[1].starts_with("read generation 0, "), "{}", ran.out);
            assert!(
                lines[2].starts_with("last fact committed at 2"),
                "{}",
                ran.out
            );
            assert_eq!(lines[3], "lost 0:1..0:102", "{}", ran.out);
            assert!(lines[4].starts_with("next: kvik verify"), "{}", ran.out);
            assert_eq!(lines.len(), 5, "{}", ran.out);
            assert!(ran.err.contains("not a whole restore"), "{}", ran.err);
        }
        let v = kvik(&["verify", "--store", store.to_str().unwrap()], &[]);
        assert_eq!(v.code, 0, "{}{}", v.out, v.err);
    }
}

#[test]
fn a_wrong_backup_key_exits_1_and_names_the_key_file() {
    let (dir, bucket) = (Dir::new("wrong-key"), FakeBucket::new());
    let (port, _) = backed_up(&dir, &bucket);
    std::fs::write(dir.join("other"), [9; 32]).unwrap();
    let ran = Restore {
        key: "other",
        ..Restore::drill(&dir, port)
    }
    .run();
    assert_eq!(ran.code, 1, "{}", ran.err);
    assert!(ran.err.contains("--key-file"), "{}", ran.err);
}

#[test]
fn a_service_that_reports_no_checksum_exits_1_and_is_named_as_the_cause() {
    let (dir, bucket) = (Dir::new("no-checksum"), FakeBucket::new());
    let (port, _) = backed_up(&dir, &bucket);
    bucket.set_checksums(Checksums::NotReported);
    let ran = Restore::drill(&dir, port).run();
    assert_eq!(ran.code, 1, "{}", ran.err);
    assert!(ran.err.contains("same answer"), "{}", ran.err);
}

#[test]
fn an_unreachable_endpoint_exits_75_and_a_second_run_finishes() {
    let (dir, bucket) = (Dir::new("unreachable"), FakeBucket::new());
    let (port, source) = backed_up(&dir, &bucket);
    // A reserved port, which no other test's server is given.
    let ran = Restore::drill(&dir, 1).run();
    assert_eq!(ran.code, 75, "{}", ran.err);
    assert!(ran.err.contains("the same command again"), "{}", ran.err);
    let ran = Restore::drill(&dir, port).run();
    check(&dir, &ran, "drill of ", &source);
}

#[test]
fn a_wrong_secret_exits_1_and_shows_no_secret() {
    let dir = Dir::new("wrong-secret");
    let port = serve(FakeBucket::new(), Mode::Serve);
    let ran = Restore::drill(&dir, port)
        .set(SECRET, "hush-hush-hush")
        .run();
    assert_eq!(ran.code, 1, "{}", ran.err);
    assert!(ran.err.contains(SECRET), "{}", ran.err);
}

#[test]
fn a_wrong_bucket_exits_1_and_names_the_bucket_option() {
    let dir = Dir::new("wrong-bucket");
    let port = serve(FakeBucket::new(), Mode::Serve);
    let ran = Restore {
        bucket: "another",
        ..Restore::drill(&dir, port)
    }
    .run();
    assert_eq!(ran.code, 1, "{}", ran.err);
    assert!(ran.err.contains("--bucket"), "{}", ran.err);
}

#[test]
fn missing_credentials_exit_2_name_the_variable_and_contact_nothing() {
    let (dir, bucket) = (Dir::new("no-credentials"), FakeBucket::new());
    let port = serve(bucket.clone(), Mode::Serve);
    for missing in [&[ID][..], &[SECRET], &[ID, SECRET]] {
        let mut restore = Restore::drill(&dir, port);
        restore.vars.retain(|(name, _)| !missing.contains(name));
        let ran = restore.run();
        assert_eq!(ran.code, 2, "{}", ran.err);
        for name in [ID, SECRET] {
            let named = ran.err.contains(name);
            assert_eq!(named, missing.contains(&name), "{}", ran.err);
        }
        assert!(!ran.err.contains("usage:"), "{}", ran.err);
        assert!(!dir.join("restored").exists());
    }
    assert_eq!(bucket.count(FakeOp::Any), 0);
}

/// Every path under `dir`, relative to it.
fn listing(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut left = vec![dir.to_path_buf()];
    while let Some(d) = left.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            found.push(p.strip_prefix(dir).unwrap().to_path_buf());
            if p.is_dir() {
                left.push(p);
            }
        }
    }
    found.sort();
    found
}

#[test]
fn a_full_restore_over_a_store_in_service_exits_1_says_so_and_sends_no_request() {
    let (dir, bucket) = (Dir::new("in-service"), FakeBucket::new());
    let (port, _) = backed_up(&dir, &bucket);
    let restore = Restore {
        drill: false,
        ..Restore::drill(&dir, port)
    };
    assert_eq!(restore.run().code, 0);
    let store = dir.join("restored");
    let s = block_on(Store::open(StoreConfig::new(&store, "Etc/UTC"))).unwrap();
    block_on(s.shutdown()).unwrap();
    drop(s);
    let before = (listing(&store), bucket.keys(), bucket.count(FakeOp::Any));
    let ran = restore.run();
    assert_eq!(ran.code, 1, "{}{}", ran.out, ran.err);
    assert!(ran.err.contains("in service since"), "{}", ran.err);
    assert!(ran.err.contains("new or empty directory"), "{}", ran.err);
    assert_eq!(ran.out, "");
    let after = (listing(&store), bucket.keys(), bucket.count(FakeOp::Any));
    assert_eq!(after, before);
    let v = kvik(&["verify", "--store", store.to_str().unwrap()], &[]);
    assert_eq!(v.code, 0, "{}{}", v.out, v.err);
}

#[test]
fn a_restore_into_a_directory_of_a_live_store_exits_1_and_creates_nothing() {
    let (dir, bucket) = (Dir::new("inside"), FakeBucket::new());
    let port = serve(bucket.clone(), Mode::Serve);
    let live = dir.join("live");
    let config = StoreConfig::new(&live, "Etc/UTC").create_if_missing(true);
    let s = block_on(Store::open(config)).unwrap();
    for (inside, drill) in [("restored", true), ("data/restored", false)] {
        let ran = Restore {
            drill,
            store: live.join(inside),
            ..Restore::drill(&dir, port)
        }
        .run();
        assert_eq!(ran.code, 1, "{}", ran.err);
        assert!(ran.err.contains("inside the store in"), "{}", ran.err);
        assert!(ran.err.contains("a directory outside it"), "{}", ran.err);
        assert!(!live.join(inside).exists());
    }
    assert_eq!(bucket.count(FakeOp::Any), 0);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_restore_from_a_stores_own_directory_goes_beside_it_and_not_inside_it() {
    let (dir, bucket) = (Dir::new("beside"), FakeBucket::new());
    let (port, _) = backed_up(&dir, &bucket);
    let live = dir.join("live");
    let config = StoreConfig::new(&live, "Etc/UTC").create_if_missing(true);
    let s = block_on(Store::open(config)).unwrap();
    block_on(s.shutdown()).unwrap();
    let before = listing(&live);
    let restore = |store: &str, drill| {
        Restore {
            drill,
            store: store.into(),
            ..Restore::drill(&dir, port)
        }
        .run_in(&live)
    };
    for (name, drill) in [("today", true), ("full", false)] {
        let ran = restore(&format!("../restores/{name}"), drill);
        assert_eq!(ran.code, 0, "{}", ran.err);
        let restored = dir.join("restores").join(name);
        assert!(restored.join("STORE").is_file());
        assert_eq!(listing(&live), before);
        let v = kvik(&["verify", "--store", restored.to_str().unwrap()], &[]);
        assert_eq!(v.code, 0, "{}{}", v.out, v.err);
    }
    let asked = bucket.count(FakeOp::Any);
    for inside in [
        "restored",
        "a/../restored",
        "../live/restored",
        "new/../../live/restored",
    ] {
        for drill in [true, false] {
            let ran = restore(inside, drill);
            assert_eq!(ran.code, 1, "{inside}: {}", ran.err);
            assert!(ran.err.contains("inside the store in"), "{}", ran.err);
            assert_eq!(listing(&live), before, "{inside}");
        }
    }
    assert_eq!(bucket.count(FakeOp::Any), asked);
}

#[test]
fn a_restore_into_the_working_directory_can_be_run_again() {
    for drill in [true, false] {
        let (dir, bucket) = (Dir::new(&format!("dot-{drill}")), FakeBucket::new());
        let (port, _) = backed_up(&dir, &bucket);
        let cwd = dir.join("restored");
        std::fs::create_dir(&cwd).unwrap();
        let restore = Restore {
            drill,
            store: ".".into(),
            ..Restore::drill(&dir, port)
        };
        let first = restore.run_in(&cwd);
        assert_eq!(first.code, 0, "{}", first.err);
        let again = restore.run_in(&cwd);
        assert_eq!((again.code, &again.out), (0, &first.out), "{}", again.err);
    }
}

#[test]
fn a_non_empty_target_exits_1_and_changes_nothing() {
    let (dir, bucket) = (Dir::new("not-empty"), FakeBucket::new());
    let port = serve(bucket.clone(), Mode::Serve);
    let file = dir.join("restored").join("notes");
    std::fs::create_dir(dir.join("restored")).unwrap();
    std::fs::write(&file, "kept").unwrap();
    for drill in [true, false] {
        let ran = Restore {
            drill,
            ..Restore::drill(&dir, port)
        }
        .run();
        assert_eq!(ran.code, 1, "{}", ran.err);
        assert!(ran.err.contains("empty directory"), "{}", ran.err);
        assert_eq!(std::fs::read(&file).unwrap(), b"kept");
        assert_eq!(listing(&dir.join("restored")), [PathBuf::from("notes")]);
    }
    assert_eq!(bucket.count(FakeOp::Any), 0);
}

/// Answers every request on a loopback port with status 400 and `message`; returns the port.
fn refusing(message: String) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let body = Arc::new(format!(
        "<Error><Code>InvalidToken</Code><Message>{message}</Message></Error>"
    ));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let head = BufReader::new(stream.try_clone().unwrap()).lines();
            for line in head {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            let head = format!(
                "HTTP/1.1 400 X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all((head + &body).as_bytes());
        }
    });
    port
}

/// [`kvik`] checks the output of every other case too.
#[test]
fn no_output_holds_a_secret_or_token_a_server_echoes() {
    let dir = Dir::new("echo");
    let secret = fake_credentials().secret_access_key;
    for echoed in [token(), secret] {
        let port = refusing(format!("not valid: {echoed}"));
        let ran = Restore::drill(&dir, port).run();
        assert_eq!(ran.code, 1, "{}", ran.err);
        assert!(ran.err.contains("not valid: [redacted]"), "{}", ran.err);
        assert!(ran.err.contains(TOKEN), "{}", ran.err);
    }
}
