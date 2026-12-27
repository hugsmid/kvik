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

use crate::common::{Fixture, Refusing, block_on, listed};

pub const KEY: [u8; 32] = [7; 32];

/// A shut fixture store with a log of two sealed segments, and a bucket holding them and every record but the last.
#[allow(dead_code)]
pub fn bucket() -> (Fixture, Arc<MemSink>) {
    let mut f = sealing(Duration::from_millis(20));
    await_listed(&mut f, 1, |_| {});
    emit(&mut f);
    await_listed(&mut f, 2, |_| {});
    f.shut();
    upload(f)
}

/// [`bucket`] with at least `segments` sealed segments, each of the batches written in `seal` of the log's own clock.
#[allow(dead_code)]
pub fn bucket_of(segments: usize, seal: Duration) -> (Fixture, Arc<MemSink>) {
    let mut f = sealing(seal);
    await_listed(&mut f, segments, emit);
    f.shut();
    upload(f)
}

/// The fixture's store open with compaction on, whose files are refused: the store then lists its sealed segments,
/// which is what a backup uploads, and compacts none.
fn sealing(seal: Duration) -> Fixture {
    let mut f = Fixture::new();
    f.shut();
    let mut env = f.env.clone();
    env.fs = Refusing::compacted_files(env.fs);
    let mut config = kvik::StoreConfig::new(&f.dir, "Etc/UTC")
        .compaction(kvik::CompactionConfig::default().enabled(true))
        .env(env);
    config.log.seal_interval = seal;
    f.store = Some(block_on(kvik::Store::open(config)).unwrap());
    f
}

fn emit(f: &mut Fixture) {
    f.emit(&[kvik::Reading::new(f.ids[0], f.at(0), kvik::Value::F64(1.0))]);
}

fn await_listed(f: &mut Fixture, n: usize, each: fn(&mut Fixture)) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while listed(&f.fs, &f.dir) < n {
        assert!(Instant::now() < deadline, "segment {n} was not listed");
        f.clock.advance(Duration::from_secs(1));
        each(f);
        f.store.as_ref().unwrap().tick().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn upload(f: Fixture) -> (Fixture, Arc<MemSink>) {
    let id = f.store_id();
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
                return (f, sink);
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
