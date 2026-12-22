//! A fixture store backed up into an in-memory bucket.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kvik::env::{Fs, OpenMode};
use kvik_backup::LocalStore;
use kvik_backup::envelope::ChunkedXChaCha;
use kvik_backup::fake::{DirectPort, MemSink};
use kvik_backup::keys::Keys;
use kvik_backup::upload::{BackupDriver, Step, UploadConfig, Uploader};
use kvik_files::appender::{Appender, Opened};

use crate::common::{Fixture, block_on};

pub const KEY: [u8; 32] = [7; 32];

/// A shut fixture store with its log sealed, and a bucket holding its sealed segments and records.
#[allow(dead_code)]
pub fn bucket() -> (Fixture, Arc<MemSink>) {
    bucket_of(1, Duration::from_millis(20))
}

/// [`bucket`] with at least `segments` sealed segments, each of the batches written in `seal` of the log's own clock.
pub fn bucket_of(segments: usize, seal: Duration) -> (Fixture, Arc<MemSink>) {
    (0..50)
        .find_map(|_| try_bucket(segments, seal))
        .expect("every attempt compacted before the store shut")
}

/// `None` when the chunk job compacted a segment first.
fn try_bucket(segments: usize, seal: Duration) -> Option<(Fixture, Arc<MemSink>)> {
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
    config.log.seal_interval = seal;
    f.store = Some(block_on(kvik::Store::open(config)).unwrap());
    let listed = |f: &Fixture| {
        let b = f.fs.read(&f.dir.join("MANIFEST")).unwrap();
        let m = kvik_log::manifest::read_manifest(&b, &id).unwrap();
        kvik_log::manifest::listed_segments(&b, &m).len()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while listed(&f) < segments {
        assert!(Instant::now() < deadline, "too few segments were listed");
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

pub fn write(f: &Fixture, name: &str, bytes: &[u8]) {
    let file = f.fs.open(Path::new(name), OpenMode::CreateNew).unwrap();
    file.write_at(bytes, 0).unwrap();
    file.sync_all().unwrap();
}
