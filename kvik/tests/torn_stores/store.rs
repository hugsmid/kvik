//! Base stores written through kvik's public API on an in-memory file system, their layout, and what an open sees.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Duration;

use kvik::env::{Env, FixedBootId, ManualClock, MemFs};
use kvik::{
    Kind, LogConfig, Reader, ReaderConfig, Reading, SeriesId, SeriesSpec, Span, Store, StoreConfig,
    Timestamp, Value, View,
};

pub const DIR: &str = "torn/store";
pub const BOOT_A: [u8; 16] = [1; 16];
pub const BOOT_B: [u8; 16] = [2; 16];

pub fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let mut f = std::pin::pin!(f);
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        thread::park();
    }
}

fn start() -> Timestamp {
    "2026-01-05T12:00:00Z".parse().unwrap()
}

pub fn text(k: u32) -> String {
    format!("F-{k:05}")
}

pub struct World {
    pub fs: Arc<MemFs>,
    pub boot: Arc<FixedBootId>,
    pub clock: ManualClock,
    pub series: SeriesId,
    /// `log/MARK` as it stood after the first half of the writes and a clean shutdown.
    pub mid_mark: Vec<u8>,
}

impl World {
    pub fn env_on(&self, fs: Arc<MemFs>) -> Env {
        let mut env = Env::test(self.clock.clone());
        env.fs = fs;
        env.boot = self.boot.clone();
        env
    }

    fn config(&self, seal: Option<Duration>) -> StoreConfig {
        let mut log = LogConfig::default();
        log.segment_size = 16 << 20;
        if let Some(s) = seal {
            log.seal_interval = s;
        }
        let mut c = StoreConfig::new(DIR, "Europe/London")
            .create_if_missing(true)
            .env(self.env_on(self.fs.clone()))
            .log(log);
        // The spec model is log-only (§3 Recovery rule 2): a compacted copy outlives log damage (§8 Corrupt block).
        c.compaction.enabled = false;
        c
    }

    pub fn log_files(&self) -> Vec<PathBuf> {
        let mut v: Vec<_> = self
            .fs
            .paths()
            .into_iter()
            .filter(|p| p.starts_with(Path::new(DIR).join("log")))
            .collect();
        v.sort();
        v
    }

    pub fn mark_path() -> PathBuf {
        Path::new(DIR).join("log/MARK")
    }
}

/// `n` batches of one text fact each; a medium store seals a segment every `seal_every` batches.
pub fn build(n: u32, medium: bool) -> World {
    let mut w = World {
        fs: Arc::new(MemFs::new()),
        boot: Arc::new(FixedBootId::new(Some(BOOT_A))),
        clock: ManualClock::new(start()),
        series: SeriesId(0),
        mid_mark: Vec::new(),
    };
    let seal = medium.then(|| Duration::from_millis(15));
    let mut s = block_on(Store::open(w.config(seal))).expect("base open");
    w.series = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    for k in 0..n {
        if k == n / 2 {
            block_on(s.shutdown()).unwrap();
            drop(s);
            w.mid_mark = w.fs.read(&World::mark_path()).unwrap();
            s = block_on(Store::open(w.config(None))).expect("base reopen");
        }
        let r = Reading::new(
            w.series,
            start() + Span::from_secs(k as i64),
            Value::Text(text(k)),
        );
        block_on(s.emit(&[r])).unwrap();
        if medium && k < n / 2 && k % 6 == 5 {
            wait_sealed(&w, text(k).as_bytes());
        }
    }
    block_on(s.shutdown()).unwrap();
    drop(s);
    w
}

fn wait_sealed(w: &World, needle: &[u8]) {
    for _ in 0..2_000 {
        let sealed = w.log_files().iter().any(|p| {
            p.extension().is_some_and(|e| e == "kvl")
                && w.fs
                    .read(p)
                    .is_some_and(|b| b.windows(needle.len()).any(|x| x == needle))
        });
        if sealed {
            return;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

#[derive(Clone, Debug)]
pub struct Batch {
    pub start: usize,
    pub end: usize,
    pub first: u64,
    pub last: u64,
    pub fact: Option<u32>,
    /// Byte ranges inside the batch that no checksum covers (body padding).
    pub padding: Vec<(usize, usize)>,
}

#[derive(Clone, Debug)]
pub struct Segment {
    pub path: PathBuf,
    pub sealed: bool,
    pub in_use: bool,
    pub batches: Vec<Batch>,
}

fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Walks blocks per `format.md` A.2/A.4/A.7 of an undamaged segment.
pub fn parse_segment(path: &Path, b: &[u8]) -> Segment {
    let mut batches = Vec::new();
    let mut o = 64;
    let mut start = 64;
    let mut padding = Vec::new();
    while o + 16 <= b.len() && b[o] != 0 {
        let ty = b[o];
        let len = u32le(b, o + 4) as usize;
        let body = o + 16;
        let next = body + len.div_ceil(8) * 8;
        if next > body + len {
            padding.push((body + len, next));
        }
        if ty == 0x0F {
            let first = u64le(b, body + 8);
            let last = u64le(b, body + 16);
            let fact = find_fact(&b[start..next]);
            batches.push(Batch {
                start,
                end: next,
                first,
                last,
                fact,
                padding: std::mem::take(&mut padding),
            });
            start = next;
        } else if ty >= 0x10 {
            break;
        }
        o = next;
    }
    let sealed = path.extension().is_some_and(|e| e == "kvl");
    let in_use = u64le(b, 24) != 0 || !batches.is_empty();
    Segment {
        path: path.to_path_buf(),
        sealed,
        in_use,
        batches,
    }
}

fn find_fact(b: &[u8]) -> Option<u32> {
    let i = b.windows(2).position(|x| x == b"F-")?;
    std::str::from_utf8(b.get(i + 2..i + 7)?).ok()?.parse().ok()
}

pub fn layout(w: &World) -> Vec<Segment> {
    w.log_files()
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "open" || e == "kvl"))
        .map(|p| {
            let b = w.fs.read(&p).unwrap();
            parse_segment(&p, &b)
        })
        .filter(|s| s.in_use)
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Loss {
    pub kind: String,
    pub cause: String,
    pub first: Option<u64>,
    pub last: Option<u64>,
}

#[derive(Clone, Debug)]
pub enum Seen {
    Opened {
        facts: BTreeSet<u32>,
        losses: Vec<Loss>,
        extra: usize,
    },
    Refused(String),
}

fn facts_of(r: &Reader, id: SeriesId) -> Result<(BTreeSet<u32>, usize), String> {
    let range = start() + Span::from_secs(-1_000_000)..start() + Span::from_secs(1_000_000);
    let mut set = BTreeSet::new();
    let mut extra = 0;
    for f in r
        .facts(id, range, View::History)
        .map_err(|e| format!("query: {e}"))?
    {
        let f = f.map_err(|e| format!("query: {e}"))?;
        match &f.value {
            Value::Text(t)
                if t.strip_prefix("F-")
                    .and_then(|n| n.parse::<u32>().ok())
                    .is_some() =>
            {
                let k: u32 = t[2..].parse().unwrap();
                if !set.insert(k) || t != &text(k) {
                    extra += 1;
                }
            }
            _ => extra += 1,
        }
    }
    Ok((set, extra))
}

fn losses(l: &[kvik::LossReport]) -> Vec<Loss> {
    l.iter()
        .map(|l| Loss {
            kind: format!("{:?}", l.kind),
            cause: format!("{:?}", l.cause),
            first: l.first.map(|p| p.sequence),
            last: l.last.map(|p| p.sequence),
        })
        .collect()
}

/// A reader process opened on an independent copy of the files, before any writer recovers them.
pub fn open_reader(w: &World) -> Seen {
    let fs = Arc::new(w.fs.snapshot());
    match Reader::open(ReaderConfig::new(DIR).env(w.env_on(fs))) {
        Err(e) => Seen::Refused(format!("{e:?}")),
        Ok(r) => match facts_of(&r, w.series) {
            Ok((facts, extra)) => Seen::Opened {
                facts,
                losses: losses(&r.losses()),
                extra,
            },
            Err(e) => Seen::Refused(e),
        },
    }
}

pub fn open_writer(w: &World) -> Seen {
    let mut c = w.config(None);
    c.log.segment_size = 16 << 20;
    match block_on(Store::open(c)) {
        Err(e) => Seen::Refused(format!("{e:?}")),
        Ok(s) => {
            let out = match facts_of(&s.reader(), w.series) {
                Ok((facts, extra)) => Seen::Opened {
                    facts,
                    losses: losses(&s.losses()),
                    extra,
                },
                Err(e) => Seen::Refused(e),
            };
            let _ = block_on(s.shutdown());
            out
        }
    }
}
