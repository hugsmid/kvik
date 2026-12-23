//! `kvik health`, run as its own process on a real directory beside the writer: what it says of a stalled backup, and
//! its exit status.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kvik::{
    BackupConfig, BackupSink, CompactionConfig, Encryption, Kind, ListPage, LogConfig, Reading,
    SeriesSpec, SinkError, SinkFuture, Store, StoreConfig, Stored, Value, ValueType,
};
use kvik_backup::fake::{MemSink, block_on};

/// A bucket whose uploads fail while it is down.
#[derive(Default)]
struct Bucket {
    inner: MemSink,
    down: AtomicBool,
}

impl BackupSink for Bucket {
    fn put<'a>(&'a self, key: &'a str, bytes: Arc<[u8]>, sha: [u8; 32]) -> SinkFuture<'a, Stored> {
        if self.down.load(Ordering::SeqCst) {
            let reason = "the network is down".into();
            return Box::pin(async { Err(SinkError::Transient { reason }) });
        }
        self.inner.put(key, bytes, sha)
    }
    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>> {
        self.inner.stat(key)
    }
    fn get<'a>(
        &'a self,
        key: &'a str,
        range: Option<std::ops::Range<u64>>,
    ) -> SinkFuture<'a, Vec<u8>> {
        self.inner.get(key, range)
    }
    fn list<'a>(
        &'a self,
        prefix: &'a str,
        start_after: Option<&'a str>,
    ) -> SinkFuture<'a, ListPage> {
        self.inner.list(prefix, start_after)
    }
}

struct Said {
    code: Option<i32>,
    rows: Vec<Vec<String>>,
    all: String,
}

impl Said {
    fn has(&self, row: &[&str]) -> bool {
        self.rows.iter().any(|r| r == row)
    }
}

fn health(dir: &Path) -> Said {
    let o = Command::new(env!("CARGO_BIN_EXE_kvik"))
        .args(["health", "--store"])
        .arg(dir)
        .output()
        .unwrap();
    let out = String::from_utf8(o.stdout).unwrap();
    Said {
        code: o.status.code(),
        rows: out
            .lines()
            .map(|l| l.split_whitespace().map(String::from).collect())
            .collect(),
        all: format!("{out}{}", String::from_utf8_lossy(&o.stderr)),
    }
}

#[test]
fn health_exits_non_zero_and_names_the_stall_while_the_backup_is_stalled() {
    let dir = std::env::temp_dir().join(format!("kvik-health-stalled-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut log = LogConfig::default();
    log.segment_size = 16 << 20;
    log.seal_interval = Duration::from_secs(1);
    let config = StoreConfig::new(&dir, "Etc/UTC")
        .create_if_missing(true)
        .log(log)
        .compaction(CompactionConfig::default().enabled(true))
        .backup(BackupConfig::default().stall_after(Duration::from_secs(1)));
    let s = block_on(Store::open(config)).unwrap();
    let gauge = Kind::Gauge {
        value: ValueType::F64,
    };
    let id = block_on(s.define_series(SeriesSpec::new("site/a/power", gauge, "W"))).unwrap();
    let bucket = Arc::new(Bucket::default());
    block_on(s.attach_backup(bucket.clone(), Encryption::Key([7; 32]))).unwrap();
    // Emits until `done`, so that segments go on being sealed, and asks the tool each time.
    let until = |what: &str, done: &dyn Fn(&Said) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            block_on(s.emit(&[Reading::new(id, s.now(), Value::F64(1.0))])).unwrap();
            let said = health(&dir);
            if done(&said) {
                return said;
            }
            assert!(Instant::now() < deadline, "{what}:\n{}", said.all);
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let ok = |h: &Said| h.code == Some(0) && h.has(&["status", "health", "ok"]);
    until("the store never said it is well", &ok);
    bucket.down.store(true, Ordering::SeqCst);
    let said = until("the stall was never named", &|h| {
        h.has(&["status", "reason", "backup_stalled"])
    });
    assert_eq!(said.code, Some(1), "{}", said.all);
    assert!(said.has(&["status", "health", "degraded"]), "{}", said.all);
    assert!(said.all.contains("needs attention"), "{}", said.all);
    assert!(
        !said.rows.iter().any(|r| r.iter().any(|c| c == "partial")),
        "{}",
        said.all
    );
    bucket.down.store(false, Ordering::SeqCst);
    until("the stall never ended", &ok);
    block_on(s.shutdown()).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}
