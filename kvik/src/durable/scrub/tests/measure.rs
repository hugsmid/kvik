//! The check's cost on a real file system (repair design 2.2 Cost, I-C): its read rate and CPU share under the default
//! share, and the latency of range reads of the same files beside it. Ignored; run in release with
//! `KVIK_SCRUB_DIR` set to an empty directory, and `KVIK_SCRUB_BYTES` (default 2 GiB).

use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use kvik_log::fs::StdFs;
use kvik_log::writer::share::{Governor, ShareConfig, Verdict, WriterState};

use super::*;
use crate::env::SystemClock;

const FILE: usize = 64 << 20;
const RANGE: usize = 64 << 10;

fn xorshift(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}

/// User and system time of the calling thread, in clock ticks.
fn thread_ticks() -> u64 {
    let s = std::fs::read_to_string("/proc/thread-self/stat").unwrap();
    let rest = &s[s.rfind(')').unwrap() + 2..];
    let f: Vec<&str> = rest.split(' ').collect();
    f[11].parse::<u64>().unwrap() + f[12].parse::<u64>().unwrap()
}

fn pct(v: &mut [Duration], p: usize) -> Duration {
    v.sort_unstable();
    v.get((v.len() * p / 100).min(v.len().saturating_sub(1)))
        .copied()
        .unwrap_or_default()
}

/// Random range reads of `paths` for `window` or until `stop`, from dropped caches; their latencies.
fn ranges(paths: &[PathBuf], stop: &AtomicBool, seed: u64) -> Vec<Duration> {
    let window = Duration::from_secs(60);
    for p in paths {
        let f = StdFs.open(p, kvik_log::fs::OpenMode::Read).unwrap();
        f.drop_cache().unwrap();
    }
    let start = Instant::now();
    let files: Vec<std::fs::File> = paths
        .iter()
        .map(|p| std::fs::File::open(p).unwrap())
        .collect();
    let mut x = seed;
    let mut buf = vec![0u8; RANGE];
    let mut out = Vec::new();
    while !stop.load(Ordering::Relaxed) && start.elapsed() < window {
        let f = &files[(xorshift(&mut x) % files.len() as u64) as usize];
        let off = xorshift(&mut x) % (FILE - RANGE) as u64;
        let t = Instant::now();
        f.read_exact_at(&mut buf, off).unwrap();
        out.push(t.elapsed());
        std::thread::sleep(Duration::from_millis(5));
    }
    out
}

#[test]
#[ignore = "a measurement: minutes of real IO"]
fn measure_the_check_on_a_real_file_system() {
    let Some(root) = std::env::var_os("KVIK_SCRUB_DIR").map(PathBuf::from) else {
        return;
    };
    let bytes: u64 = std::env::var("KVIK_SCRUB_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2 << 30);
    let fs: Arc<dyn Fs> = Arc::new(StdFs);
    let cat = Fake::default();
    let mut paths = Vec::new();
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut buf = vec![0u8; FILE];
    let t = Instant::now();
    for i in 0..bytes.div_ceil(FILE as u64) {
        let key = compacted(i + 1);
        let p = crate::durable::compact::publish::final_path(&root, 1, key.file_id);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        for c in buf.chunks_mut(8) {
            c.copy_from_slice(&xorshift(&mut x).to_le_bytes());
        }
        std::fs::write(&p, &buf).unwrap();
        std::fs::File::open(&p).unwrap().sync_all().unwrap();
        fs.open(&p, kvik_log::fs::OpenMode::Read)
            .unwrap()
            .drop_cache()
            .unwrap();
        cat.0.lock().unwrap().live.insert(key, sha(&buf));
        paths.push(p);
    }
    eprintln!("wrote {} files in {:?}", paths.len(), t.elapsed());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::default());
    let total = (paths.len() * FILE) as u64;
    state::write(
        &*fs,
        &root,
        &State {
            pass_start: clock.wall().0 - 2 * DAY.as_nanos() as i64,
            total,
            done: 0,
            next: compacted(1),
            last_complete: None,
            pending: Vec::new(),
        },
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let base = std::thread::scope(|sc| {
        let h = sc.spawn(|| ranges(&paths, &stop, 1));
        h.join().unwrap()
    });
    stop.store(false, Ordering::Relaxed);
    let handle = Arc::new(Handle::default());
    let mut s = Scrub::new(Parts {
        fs: fs.clone(),
        dir: root.clone(),
        clock: clock.clone(),
        period: DAY,
        source: Box::new(cat.clone()),
        latch: Arc::new(Latch::default()),
        handle: handle.clone(),
    });
    let cfg = ShareConfig::for_cores(4);
    let (during, elapsed, ticks) = std::thread::scope(|sc| {
        let h = sc.spawn(|| ranges(&paths, &stop, 2));
        let w = WriterState::default();
        let t0 = Instant::now();
        let ticks0 = thread_ticks();
        let mut g = Governor::new(cfg, Duration::ZERO);
        loop {
            let piece = match s.next() {
                Next::Idle => break,
                Next::Cpu => None,
                Next::Device(b) => Some(b),
            };
            if let Verdict::Wait { until, .. } = g.admit(t0.elapsed(), piece, &w) {
                std::thread::sleep(until.saturating_sub(t0.elapsed()));
                continue;
            }
            let a = t0.elapsed();
            s.step();
            g.worked(a, t0.elapsed(), piece, &w);
        }
        let out = (t0.elapsed(), thread_ticks() - ticks0);
        stop.store(true, Ordering::Relaxed);
        (h.join().unwrap(), out.0, out.1)
    });
    let st = handle.stats(clock.wall());
    let (mut base, mut during) = (base, during);
    let cpu = ticks as f64 / 100.0 / elapsed.as_secs_f64();
    eprintln!(
        "share cpu {} io {} MiB/s; checked {} files {} MiB in {:.1} s: {:.2} MiB/s, cpu {:.4} of a core",
        cfg.cpu_share,
        cfg.io_rate >> 20,
        st.files_checked,
        st.bytes_checked >> 20,
        elapsed.as_secs_f64(),
        st.bytes_checked as f64 / (1 << 20) as f64 / elapsed.as_secs_f64(),
        cpu
    );
    eprintln!(
        "range reads of {} KiB over 60 s from dropped caches: alone n {} p50 {:?} p99 {:?}; beside the check n {} p50 {:?} p99 {:?}",
        RANGE >> 10,
        base.len(),
        pct(&mut base, 50),
        pct(&mut base, 99),
        during.len(),
        pct(&mut during, 50),
        pct(&mut during, 99)
    );
    assert!(
        st.files_checked >= paths.len() as u64,
        "the next pass may begin at once"
    );
}
