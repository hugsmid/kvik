//! What the status file's look costs with a loss open (Q-13228): the look that is due, which reads what the log took
//! since the last one, and the looks between, which read nothing.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Instant;

use kvik_log::fs::{Fs, OpenMode, StdFs};

use super::*;
use crate::Timestamp;
use crate::config::{LogConfig, StoreConfig};
use crate::durable::{Emitted, Writer, tests::wait};
use crate::env::{Env, ManualClock};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Reading, SeriesId, Value};

const LOOKS: usize = 20;

/// The calling thread's time on a core, and the bytes its reads returned.
fn used() -> (Duration, u64) {
    // The time is brought up to date only when the scheduler runs.
    std::thread::yield_now();
    let cpu = std::fs::read_to_string("/proc/thread-self/schedstat").unwrap();
    let io = std::fs::read_to_string("/proc/thread-self/io").unwrap();
    let ns = cpu.split(' ').next().unwrap().parse().unwrap();
    let rchar = io.lines().find_map(|l| l.strip_prefix("rchar: ")).unwrap();
    (Duration::from_nanos(ns), rchar.parse().unwrap())
}

struct Look {
    wall: Duration,
    cpu: Duration,
    read: u64,
}

/// One look; panics when the losses were never read, as when the store's own hook is at it.
fn look(w: &Writer) -> Look {
    let (cpu, read) = used();
    let t = Instant::now();
    let reasons = w.sources.kept();
    let wall = t.elapsed();
    let (cpu_after, read_after) = used();
    let open = |r: &Reason| matches!(r, Reason::DataLost(_));
    assert!(reasons.expect("another thread reads").iter().any(open));
    Look {
        wall,
        cpu: cpu_after - cpu,
        // What `used` itself reads is a few hundred bytes.
        read: read_after - read,
    }
}

fn show(what: &str, mut looks: Vec<Look>) {
    let mut cpu: Vec<_> = looks.iter().map(|l| l.cpu).collect();
    cpu.sort_unstable();
    looks.sort_unstable_by_key(|l| l.wall);
    let (mid, last) = (&looks[looks.len() / 2], &looks[looks.len() - 1]);
    eprintln!(
        "{what}: {} looks, p50 {:?}, max {:?}; on a core p50 {:?}, max {:?}; read {} KiB",
        looks.len(),
        mid.wall,
        last.wall,
        cpu[cpu.len() / 2],
        cpu[cpu.len() - 1],
        mid.read / 1024,
    );
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let log = dir.join(kvik_log::store::LOG_DIR);
    let entries = std::fs::read_dir(log).unwrap();
    entries.map(|e| e.unwrap().path()).collect()
}

fn drop_caches(dir: &Path) {
    for p in files(dir) {
        // A page not yet synced is not dropped.
        std::fs::File::open(&p).unwrap().sync_all().unwrap();
        let f = StdFs.open(&p, OpenMode::Read).unwrap();
        assert!(f.drop_cache().unwrap());
    }
}

struct Feed {
    series: Vec<SeriesId>,
    t: i64,
}

impl Feed {
    /// `facts` in emits of `emit`, `ahead` of them not waited for. Returns the batches the log made of them.
    fn send(&mut self, w: &Arc<Writer>, facts: usize, (emit, ahead): (usize, usize)) -> u64 {
        let batches = || w.reports.log.stats().batches;
        let before = batches();
        let mut waiting = VecDeque::new();
        for _ in 0..facts / emit {
            let one = |_| {
                self.t += 1;
                let s = self.series[self.t as usize % self.series.len()];
                Reading::new(s, Timestamp(self.t * 1_000_000), Value::F64(self.t as f64))
            };
            let readings: Vec<_> = (0..emit).map(one).collect();
            if let Emitted::Queued(q) = w.emit(&readings, Intent::Normal, true).unwrap() {
                waiting.push_back(q);
            }
            if waiting.len() >= ahead {
                wait(waiting.pop_front().unwrap()).unwrap();
            }
        }
        for q in waiting {
            wait(q).unwrap();
        }
        batches() - before
    }
}

/// A store in `dir` whose start recorded one lost range, left open.
fn with_a_loss(config: &StoreConfig, dir: &Path) -> (Arc<Writer>, Feed) {
    let w = Writer::open(config).unwrap();
    let note = w
        .define(&SeriesSpec::new("a/b/note", Kind::Text, ""))
        .unwrap();
    let kind = Kind::Gauge {
        value: ValueType::F64,
    };
    let gauge = |i| SeriesSpec::new(format!("a/b/g{i}"), kind.clone(), "W");
    let series = (0..37).map(|i| w.define(&gauge(i)).unwrap()).collect();
    for (t, text) in ["LOOK-ONE", "LOOK-TWO", "LOOK-THREE"].iter().enumerate() {
        let r = Reading::new(note, Timestamp(t as i64), Value::Text((*text).into()));
        if let Emitted::Queued(q) = w.emit(&[r], Intent::Normal, true).unwrap() {
            wait(q).unwrap();
        }
    }
    w.shutdown().unwrap();
    drop(w);
    let hit = files(dir).into_iter().any(|p| {
        let mut b = std::fs::read(&p).unwrap();
        let at = b.windows(8).position(|x| x == b"LOOK-TWO");
        at.inspect(|i| b[*i] ^= 0xff).is_some() && std::fs::write(&p, b).is_ok()
    });
    assert!(hit);
    (Writer::open(config).unwrap(), Feed { series, t: 1_000 })
}

/// Run by the command in Q-13228; `KVIK_LOOK_DIR` names a directory on the disk to measure.
#[test]
#[ignore = "a measurement: minutes of real IO"]
fn measure_the_look_with_a_loss_open() {
    let Some(root) = std::env::var_os("KVIK_LOOK_DIR").map(PathBuf::from) else {
        return;
    };
    // An interval's facts at 37 and at 1,000 a second, each fact a batch of its own, several emits a batch, and one
    // large emit.
    let shapes = [
        (37, (1, 1)),
        (37, (37, 1)),
        (1_000, (1, 1)),
        (1_000, (1, 256)),
        (1_000, (1_000, 1)),
    ];
    for (rate, shape) in shapes {
        let facts = rate * 60;
        let dir = root.join(format!(
            "look-{}-{rate}-{}-{}",
            std::process::id(),
            shape.0,
            shape.1
        ));
        // On the store's clock, which only this test moves, so its own hook finds no look due.
        let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
        let config = StoreConfig::new(&dir, "Etc/UTC")
            .create_if_missing(true)
            .log(LogConfig {
                // So that a wait for every fact ends soon.
                min_sync_interval: Duration::ZERO,
                ..LogConfig::default()
            })
            .env(Env {
                fs: Arc::new(StdFs),
                ..Env::test(clock.clone())
            });
        let (w, mut feed) = with_a_loss(&config, &dir);
        let first = Instant::now();
        while w.sources.kept().is_none() {
            assert!(first.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(1));
        }
        for cold in [false, true] {
            let (mut due, mut between) = (Vec::new(), Vec::new());
            let (mut taken_by_the_hook, mut batches) = (0, 0);
            while due.len() < LOOKS {
                batches = feed.send(&w, facts, shape);
                if cold {
                    drop_caches(&dir);
                }
                clock.advance(STATUS_INTERVAL);
                let l = look(&w);
                if l.read < facts as u64 {
                    taken_by_the_hook += 1;
                    assert!(taken_by_the_hook < LOOKS);
                    continue;
                }
                due.push(l);
                between.push(look(&w));
            }
            let cache = if cold { "cold" } else { "warm" };
            let what = format!("{rate}/s, {batches} batches a look, {cache}");
            show(&format!("{what}, due"), due);
            show(&format!("{what}, between"), between);
        }
        w.shutdown().unwrap();
        drop(w);
        drop_caches(&dir);
        let t = Instant::now();
        let w = Writer::open(&config).unwrap();
        let opened = t.elapsed();
        let seeded = w.stats().ingest.start_seeded;
        let by_the_hook = lock(&w.sources.last).losses.is_some();
        show(
            &format!(
                "{rate}/s: first look after {} facts, opened in {opened:?}, seeded {seeded}, hook {by_the_hook}",
                feed.t
            ),
            vec![look(&w)],
        );
        w.shutdown().unwrap();
        drop(w);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
