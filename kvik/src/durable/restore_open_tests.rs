//! `Store::open` of a restored directory (restore-83 R2a): a real store, backed up by the upload driver into an
//! in-memory bucket, restored and opened.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kvik_backup::LocalStore;
use kvik_backup::envelope::ChunkedXChaCha;
use kvik_backup::fake::{DirectPort, MemSink, block_on};
use kvik_backup::keys::Keys;
use kvik_backup::upload::{BackupDriver, Step, UploadConfig, Uploader};
use kvik_files::appender::{Appender, Opened};
use kvik_log::fs::MemFs;
use kvik_log::store::read_descriptor;

use super::*;
use crate::consume::{DeliveryKind, ResyncCause, Select, Start};
use crate::env::ManualClock;
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::time::Timestamp;
use crate::types::{Fact, Reading, SeriesId, Value};
use crate::{LogConfig, Store, StoreConfig, View};

const KEY: [u8; 32] = [7; 32];
const SRC: &str = "source";
const DST: &str = "restored";

pub(super) struct Rig {
    pub fs: MemFs,
    pub clock: ManualClock,
}

impl Rig {
    pub fn new() -> Self {
        Rig {
            fs: MemFs::new(),
            clock: ManualClock::new(Timestamp(1_767_225_600_000_000_000)),
        }
    }

    pub fn env(&self) -> Env {
        let mut env = Env::test(self.clock.clone());
        env.fs = Arc::new(self.fs.clone());
        env.background_timers = false;
        env
    }

    pub fn config(&self, dir: &str) -> StoreConfig {
        let mut log = LogConfig::default();
        log.segment_size = 16 << 20;
        log.seal_interval = Duration::from_millis(20);
        let mut c = StoreConfig::new(dir, "Etc/UTC")
            .create_if_missing(true)
            .log(log)
            .env(self.env());
        c.chunk_job = true;
        c
    }

    pub fn open(&self, dir: &str) -> Result<Store, OpenError> {
        block_on(Store::open(self.config(dir)))
    }

    /// Seals the open segment: the seal interval passes and the store is called.
    pub fn seal(&self, s: &Store) {
        self.clock.advance(Duration::from_secs(1));
        s.tick().unwrap();
        s.settle().unwrap();
    }

    /// Uploads every sealed segment and record of the closed store in `dir` to `sink`, as a backup would.
    pub fn upload(&self, dir: &str, sink: &Arc<MemSink>) {
        let fs: Arc<dyn Fs> = Arc::new(self.fs.clone());
        let id = read_descriptor(&*fs, Path::new(dir)).unwrap().store_id;
        let wall = self.clock.wall().0;
        let Opened::Ready(app) = Appender::open(&*fs, Path::new(dir), id, 0).unwrap() else {
            panic!("the source manifest does not open");
        };
        let local = LocalStore {
            fs,
            dir: dir.into(),
        };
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
                Step::Idle => return,
                s => panic!("{s:?}"),
            }
        }
        panic!("the upload does not end");
    }

    pub fn restore(&self, dir: &str, sink: Arc<MemSink>) -> Result<Position, BackupError> {
        let env = self.env();
        block_on(restore(
            dir.into(),
            sink,
            &Encryption::Key(KEY),
            &RestoreMode::Full,
            &env,
            &ThreadPause,
        ))
    }
}

pub(super) fn gauge(name: &str) -> SeriesSpec {
    SeriesSpec::new(
        name,
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )
}

pub(super) fn emit(s: &Store, id: SeriesId, secs: i64, v: f64) {
    let t = Timestamp(1_767_225_600_000_000_000 + secs * 1_000_000_000);
    block_on(s.emit(&[Reading::new(id, t, Value::F64(v))])).unwrap();
}

pub(super) fn history(s: &Store, id: SeriesId) -> Vec<Fact> {
    let lo = Timestamp(0);
    let hi = Timestamp(i64::MAX / 2);
    s.reader()
        .facts(id, lo..hi, View::History)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

pub(super) fn shut(s: Store) {
    block_on(s.shutdown()).unwrap();
    drop(s);
}

/// A source store with two series, `n` facts each, sealed after every `per` facts; closed.
fn source(r: &Rig, n: i64, per: i64) -> (SeriesId, SeriesId) {
    let s = r.open(SRC).unwrap();
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    let b = block_on(s.define_series(gauge("site/b/power"))).unwrap();
    for i in 0..n {
        emit(&s, a, i, i as f64);
        emit(&s, b, i, -(i as f64));
        if (i + 1) % per == 0 {
            r.seal(&s);
        }
    }
    shut(s);
    (a, b)
}

#[test]
fn a_restored_store_opens_in_its_generation_and_serves_the_restored_log() {
    let r = Rig::new();
    let (a, b) = source(&r, 12, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let end = r.restore(DST, sink).unwrap();
    let src = r.open(SRC).unwrap();
    let dst = r.open(DST).unwrap();
    for id in [a, b] {
        let want: Vec<Fact> = history(&src, id)
            .into_iter()
            .filter(|f| f.position <= end)
            .collect();
        assert!(!want.is_empty());
        assert_eq!(history(&dst, id), want);
    }
    let st = dst.stats().restore;
    assert!(st.generation >= 1 && !st.restoring && !st.drill, "{st:?}");
    assert_eq!(st.restored_end, Some(end));
    let id = block_on(dst.define_series(gauge("site/c/power"))).unwrap();
    emit(&dst, id, 100, 1.0);
    let f = history(&dst, id);
    assert_eq!(f[0].position.generation, st.generation, "{f:?}");
}

#[test]
fn open_refuses_a_restored_directory_without_its_first_mark() {
    let r = Rig::new();
    source(&r, 8, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    r.restore(DST, sink).unwrap();
    r.fs.remove_file(
        &Path::new(DST)
            .join(kvik_log::store::LOG_DIR)
            .join(kvik_log::store::MARK),
    )
    .unwrap();
    assert!(matches!(
        r.open(DST),
        Err(OpenError::RestoreUnfinished { files_left: 0 })
    ));
}
