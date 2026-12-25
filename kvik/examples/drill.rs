//! A restore drill against a real S3-compatible bucket, whose requests and downloads cost money; `docs/drill.md` says
//! what it needs, what to record and what a pass is.
//!
//! `cargo run --release -p kvik --example drill -- <empty directory> [<source store>]`, with `DRILL_ENDPOINT`,
//! `DRILL_REGION`, `DRILL_BUCKET`, `DRILL_ACCESS_KEY`, `DRILL_SECRET_KEY` and `DRILL_KEY_FILE` (32 bytes) set.

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use kvik::{
    BackupError, BackupSink, Encryption, ListPage, Position, QueryError, Reader, ReaderConfig,
    RestoreMode, SeriesId, SinkError, SinkFuture, Store, StoreConfig, Stored, TimeRange, Timestamp,
    View,
};
use kvik_sink::{Credentials, S3Config, S3Sink, block_on};

type Failure = Box<dyn std::error::Error>;

#[derive(Default)]
struct Counts {
    gets: AtomicU64,
    bytes: AtomicU64,
    stats: AtomicU64,
    lists: AtomicU64,
}

/// Counts what the drill reads, and refuses to write.
struct ReadOnly<S>(S, Arc<Counts>);

impl<S: BackupSink> BackupSink for ReadOnly<S> {
    fn put<'a>(&'a self, key: &'a str, _: Arc<[u8]>, _: [u8; 32]) -> SinkFuture<'a, Stored> {
        let reason = format!("a drill tried to write {key}");
        Box::pin(async move { Err(SinkError::Failed { reason }) })
    }
    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>> {
        self.1.stats.fetch_add(1, Relaxed);
        self.0.stat(key)
    }
    fn get<'a>(&'a self, key: &'a str, range: Option<Range<u64>>) -> SinkFuture<'a, Vec<u8>> {
        Box::pin(async move {
            let bytes = self.0.get(key, range).await?;
            self.1.gets.fetch_add(1, Relaxed);
            self.1.bytes.fetch_add(bytes.len() as u64, Relaxed);
            Ok(bytes)
        })
    }
    fn list<'a>(
        &'a self,
        prefix: &'a str,
        start_after: Option<&'a str>,
    ) -> SinkFuture<'a, ListPage> {
        self.1.lists.fetch_add(1, Relaxed);
        self.0.list(prefix, start_after)
    }
}

/// Compares every series of the drill with the source as of the restored end; returns the facts compared.
fn compare(drill: &Reader, source: &Reader, end: Position) -> Result<u64, Failure> {
    let all = TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX));
    let mut compared = 0;
    for id in (1..).map(SeriesId) {
        let info = match (drill.series(id), source.series(id)) {
            (Err(QueryError::UnknownSeries), Err(QueryError::UnknownSeries)) => break,
            // Defined after the restored end, if it holds no fact up to it.
            (Err(QueryError::UnknownSeries), Ok(theirs)) => {
                if source.facts(id, all, View::AsOf(end))?.next().is_some() {
                    return Err(format!("{id}: the drill lacks {:?}", theirs.names).into());
                }
                continue;
            }
            (info, _) => info?,
        };
        // Not `latest_t`: the source goes on taking facts.
        let theirs = source.series(id)?;
        if (&theirs.names, &theirs.spec) != (&info.names, &info.spec) {
            return Err(format!("{id}: the definitions differ").into());
        }
        let mut theirs = source.facts(id, all, View::AsOf(end))?;
        for ours in drill.facts(id, all, View::AsOf(end))? {
            let (ours, theirs) = (ours?, theirs.next().transpose()?);
            if theirs.as_ref() != Some(&ours) {
                return Err(
                    format!("{id}: the drill reads {ours:?}, the source {theirs:?}").into(),
                );
            }
            compared += 1;
        }
        if let Some(fact) = theirs.next().transpose()? {
            return Err(format!("{id}: the drill lacks {fact:?}").into());
        }
    }
    Ok(compared)
}

fn drill<S: BackupSink + Clone + 'static>(
    sink: S,
    key: [u8; 32],
    dir: &Path,
    source: Option<&Path>,
) -> Result<Position, Failure> {
    let counts = Arc::new(Counts::default());
    let started = Instant::now();
    let end = loop {
        let sink = ReadOnly(sink.clone(), counts.clone());
        match block_on(Store::restore(
            dir,
            sink,
            Encryption::Key(key),
            RestoreMode::Drill,
        )) {
            Ok(r) => break r.restored_end,
            // A listing that lags, or a fault that may pass: the same call goes on in the same directory.
            Err(BackupError::Sink(e @ (SinkError::Transient { .. } | SinkError::Busy { .. })))
                if started.elapsed() < Duration::from_secs(3_600) =>
            {
                eprintln!("again in 10 s: {e}");
                std::thread::sleep(Duration::from_secs(10));
            }
            Err(e) => return Err(e.into()),
        }
    };
    println!("restored end: {end}");
    println!("restore took: {:.1} s", started.elapsed().as_secs_f64());
    println!(
        "read from the bucket: {} downloads, {} bytes, {} stats, {} listings",
        counts.gets.load(Relaxed),
        counts.bytes.load(Relaxed),
        counts.stats.load(Relaxed),
        counts.lists.load(Relaxed),
    );

    let store = block_on(Store::open(StoreConfig::new(dir, "Etc/UTC")))?;
    println!("open: {:?}", store.stats().restore);
    println!("health: {:?}", store.health());
    println!("losses: {:?}", store.losses());
    if let Some(source) = source {
        let source = Reader::open(ReaderConfig::new(source).scan_uncovered(true))?;
        println!("source losses: {:?}", source.losses());
        println!(
            "facts compared, all equal: {}",
            compare(&store.reader(), &source, end)?
        );
    }
    println!("whole drill took: {:.1} s", started.elapsed().as_secs_f64());
    block_on(store.shutdown())?;
    Ok(end)
}

fn main() -> Result<(), Failure> {
    let var = |name: &str| std::env::var(name).map_err(|_| format!("{name} is not set"));
    let mut args = std::env::args_os().skip(1);
    let dir = args
        .next()
        .ok_or("usage: drill <empty directory> [<source store>]")?;
    let source = args.next();
    let key = std::fs::read(var("DRILL_KEY_FILE")?)?;
    let key = <[u8; 32]>::try_from(key).map_err(|_| "the key file must hold 32 bytes")?;
    let credentials = Credentials::new(var("DRILL_ACCESS_KEY")?, var("DRILL_SECRET_KEY")?);
    // Path-style addressing; `with_addressing` changes it.
    let config = S3Config::new(
        var("DRILL_ENDPOINT")?,
        var("DRILL_REGION")?,
        var("DRILL_BUCKET")?,
        credentials,
    );
    drill(
        Arc::new(S3Sink::new(config)?),
        key,
        dir.as_ref(),
        source.as_deref().map(Path::new),
    )?;
    Ok(())
}
