//! The writer thread while ingest waits on blocked seals (Q-115 (n), Q-9620).

mod seal_rig;

use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kvik_log::fs::{FaultOp, MemFs};
use kvik_log::store::StoreDir;
use kvik_log::writer::{Log, LogWriter, Reason, SystemClock, Wait, WriterConfig};
use seal_rig::{T0, cfg, dir, fact, new_store};

fn blocked(log: &Log) -> usize {
    log.reasons()
        .iter()
        .filter(|r| matches!(r, Reason::SealBlocked { .. }))
        .count()
}

fn log_waiting_on_blocked_seals() -> Log {
    let fs = MemFs::new();
    for _ in 0..500 {
        fs.fail_nth(FaultOp::Rename, ".kvl", 0, io::ErrorKind::ResourceBusy);
    }
    let store = StoreDir::open(Arc::new(fs), &dir(), Some(&new_store())).unwrap();
    let c = WriterConfig {
        seal_interval: Duration::from_millis(40),
        ..cfg()
    };
    let w = LogWriter::open(store, c, Some([1; 16]), Duration::ZERO, T0).unwrap();
    let log = Log::start(w, Arc::new(SystemClock::default())).unwrap();
    for n in 1..=8 {
        log.submit(vec![fact(1, n)]).unwrap().wait().unwrap();
        let d = Instant::now() + Duration::from_secs(5);
        while blocked(&log) < n as usize {
            assert!(Instant::now() < d, "blocked {} at {n}", blocked(&log));
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    log
}

#[cfg(target_os = "linux")]
fn cpu_ticks() -> u64 {
    let s = std::fs::read_to_string("/proc/self/stat").unwrap();
    let f: Vec<&str> = s.rsplit(')').next().unwrap().split_whitespace().collect();
    f[11].parse::<u64>().unwrap() + f[12].parse::<u64>().unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn writer_thread_sleeps_while_ingest_waits_on_blocked_seals() {
    let log = log_waiting_on_blocked_seals();
    let _p = log.submit(vec![fact(1, 9)]).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        log.reasons()
            .contains(&Reason::IngestWaiting(Wait::SealBlocked))
    );
    let before = cpu_ticks();
    std::thread::sleep(Duration::from_secs(2));
    let ticks = cpu_ticks() - before;
    assert!(ticks < 40, "writer spins: {ticks} ticks in 2 s");
}

#[test]
fn shutdown_ends_queued_calls_while_seals_are_blocked() {
    let log = log_waiting_on_blocked_seals();
    let p = log.submit(vec![fact(1, 9)]).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        log.reasons()
            .contains(&Reason::IngestWaiting(Wait::SealBlocked))
    );
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(log.shutdown().is_ok());
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true), "Q-9620");
    assert!(p.wait().is_err());
}
