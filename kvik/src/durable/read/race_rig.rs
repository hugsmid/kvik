//! A file system whose listings of the log directory a test can make race a writer (design RC §8, RC-16): fail once
//! with `NotFound`, return an entry that is then gone, or return neither name of one segment.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake};
use std::time::{Duration, Instant};

use crate::env::{DirEntry, Env, Fs, FsFile, ManualClock, MemFs, OpenMode};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::time::Timestamp;
use crate::types::{Reading, SeriesId, Value};
use crate::{Store, StoreConfig};

pub(crate) const T0: i64 = 1_767_225_600_000_000_000;
const SEAL: Duration = Duration::from_millis(20);

/// One fault served by the next listing of a `log` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code, reason = "RC4 serves `NeitherName`")]
pub(crate) enum ListingFault {
    /// The listing fails with `NotFound`, as a directory read racing an unlink does.
    NotFoundOnce,
    /// The listing names `<stem>.open`, length 0, for the sealed `<stem>.kvl`: read before the seal's rename,
    /// examined after it.
    SealedWhileListed(String),
    /// The listing returns neither `<stem>.open` nor `<stem>.kvl`, as a read racing the seal's rename can.
    NeitherName(String),
}

pub(crate) fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let mut f = std::pin::pin!(f);
    let waker = std::task::Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}

/// `MemFs` with listing faults queued for the log directory; every other call passes through.
#[derive(Debug, Default)]
pub(crate) struct RaceFs {
    pub(crate) inner: MemFs,
    faults: Mutex<Vec<ListingFault>>,
    listings: Mutex<u32>,
}

impl RaceFs {
    /// Queues `fault` for the next listing of the log directory.
    pub(crate) fn arm(&self, fault: ListingFault) {
        self.faults.lock().unwrap().push(fault);
    }

    /// Listings of the log directory so far, faulted or not.
    pub(crate) fn log_listings(&self) -> u32 {
        *self.listings.lock().unwrap()
    }
}

impl Fs for RaceFs {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        if !path.ends_with("log") {
            return self.inner.read_dir(path);
        }
        *self.listings.lock().unwrap() += 1;
        let fault = {
            let mut q = self.faults.lock().unwrap();
            (!q.is_empty()).then(|| q.remove(0))
        };
        match fault {
            None => self.inner.read_dir(path),
            Some(ListingFault::NotFoundOnce) => Err(std::io::ErrorKind::NotFound.into()),
            Some(ListingFault::SealedWhileListed(stem)) => {
                let mut out = self.inner.read_dir(path)?;
                for e in &mut out {
                    if e.name == format!("{stem}.kvl") {
                        e.name = format!("{stem}.open");
                        e.len = 0;
                    }
                }
                Ok(out)
            }
            Some(ListingFault::NeitherName(stem)) => {
                let mut out = self.inner.read_dir(path)?;
                out.retain(|e| {
                    let n = &e.name;
                    *n != format!("{stem}.open") && *n != format!("{stem}.kvl")
                });
                Ok(out)
            }
        }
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

/// The stems of the sealed segments under `dir`; no listing is counted or faulted.
fn sealed(fs: &RaceFs, dir: &str) -> Vec<String> {
    let log = Path::new(dir).join(kvik_log::store::LOG_DIR);
    let names = fs.inner.read_dir(&log).unwrap().into_iter();
    names
        .filter_map(|e| e.name.strip_suffix(".kvl").map(str::to_owned))
        .collect()
}

/// A shut-down store of one series and `facts` facts on a [`RaceFs`].
pub(crate) struct RaceRig {
    pub(crate) dir: PathBuf,
    pub(crate) env: Env,
    pub(crate) fs: Arc<RaceFs>,
    pub(crate) series: SeriesId,
}

impl RaceRig {
    pub(crate) fn new(dir: &str, facts: i64) -> Self {
        let clock = ManualClock::new(Timestamp(T0));
        let fs = Arc::new(RaceFs::default());
        let mut env = Env::test(clock.clone());
        env.fs = fs.clone();
        let log = crate::LogConfig {
            seal_interval: SEAL,
            ..crate::LogConfig::default()
        };
        let store = block_on(Store::open(
            StoreConfig::new(dir, "Etc/UTC")
                .create_if_missing(true)
                .log(log)
                // The rig faults log listings; compacted facts are read from chunks without one.
                .compaction(crate::CompactionConfig::default().enabled(false))
                .env(env.clone()),
        ))
        .unwrap();
        let spec = SeriesSpec::new(
            "a/s/v",
            Kind::Gauge {
                value: ValueType::F64,
            },
            "W",
        );
        let series = block_on(store.define_series(spec)).unwrap();
        for k in 1..=facts {
            let r = Reading::new(series, Timestamp(T0 + k), Value::F64(k as f64));
            let before = sealed(&fs, dir).len();
            block_on(store.emit(&[r])).unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            while sealed(&fs, dir).len() == before {
                assert!(Instant::now() < deadline, "no segment was sealed");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        block_on(store.shutdown()).unwrap();
        RaceRig {
            dir: PathBuf::from(dir),
            env,
            fs,
            series,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::TimeRange;
    use crate::{Reader, ReaderConfig, View};

    const FACTS: i64 = 3;

    fn all() -> TimeRange {
        TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX))
    }

    /// Ok with every fact, or an error; never Ok with fewer.
    fn whole_or_err(r: &Reader, rig: &RaceRig) -> Result<(), String> {
        let Ok(it) = r.facts(rig.series, all(), View::History) else {
            return Ok(());
        };
        let rows: Result<Vec<_>, _> = it.collect();
        match rows {
            Ok(rows) if rows.len() as i64 != FACTS => {
                Err(format!("Ok with {} of {FACTS} facts", rows.len()))
            }
            _ => Ok(()),
        }
    }

    /// The hook half: the real-directory half is repro 2 of `tests/reader_races.rs`.
    #[test]
    fn a_segment_sealed_while_listed_is_read_under_its_new_name() {
        let rig = RaceRig::new("/race-sealed-listed", 8);
        let sealed = sealed(&rig.fs, "/race-sealed-listed");
        assert!(sealed.len() >= 3, "{sealed:?}");
        let r = Reader::open(ReaderConfig::new(&rig.dir).env(rig.env.clone())).unwrap();
        r.refresh().unwrap();
        rig.fs
            .arm(ListingFault::SealedWhileListed(sealed[1].clone()));
        let rows: Vec<_> = r
            .facts(rig.series, all(), View::History)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows.len(), 8);
    }

    #[test]
    fn a_log_listing_that_fails_once_is_not_an_empty_log() {
        let first = RaceRig::new("/race-listing-first", FACTS);
        first.fs.arm(ListingFault::NotFoundOnce);
        let opened = Reader::open(ReaderConfig::new(&first.dir).env(first.env.clone()));
        let first_pass = match opened {
            Ok(r) => r.refresh().map_or(Ok(()), |_| whole_or_err(&r, &first)),
            Err(_) => Ok(()),
        };

        let range = RaceRig::new("/race-listing-range", FACTS);
        let r = Reader::open(ReaderConfig::new(&range.dir).env(range.env.clone())).unwrap();
        r.refresh().unwrap();
        let before = range.fs.log_listings();
        range.fs.arm(ListingFault::NotFoundOnce);
        let range_read = whole_or_err(&r, &range);
        let listed = range.fs.log_listings() > before;

        assert_eq!(
            (first_pass, range_read.map(|()| listed)),
            (Ok(()), Ok(true)),
            "first pass, then range read (which must list the log)"
        );
    }
}
