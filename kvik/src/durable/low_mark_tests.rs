//! The store hands `limits.disk_low.fraction` to the writer (Q-8200): health reports `DiskLow` between the bytes and the share.

use std::time::{Duration, Instant};

use kvik_log::fs::MemFs;

use crate::LogConfig;
use crate::config::{DiskLow, Limits};
use crate::env::{Env, ManualClock};
use crate::health::{Health, Reason};
use crate::time::Timestamp;
use crate::{Store, StoreConfig};

fn disk_low(fraction: f64, expect: bool) -> bool {
    let fs = MemFs::new();
    fs.set_total_space(1_000_000_000);
    fs.set_free_space(150_000_000);
    let clock = ManualClock::new(Timestamp(1_767_225_600_000_000_000));
    let mut env = Env::test(clock.clone());
    env.fs = std::sync::Arc::new(fs.clone());
    let limits = Limits {
        disk_low: DiskLow {
            fraction,
            bytes: 1_000,
        },
        disk_critical: 100,
        ..Limits::default()
    };
    let store = block_on(Store::open(
        StoreConfig::new("low-mark", "Etc/UTC")
            .create_if_missing(true)
            .log(LogConfig {
                segment_size: 16 << 20,
                ..LogConfig::default()
            })
            .limits(limits)
            .env(env),
    ))
    .unwrap();
    let low = |store: &Store| match store.health() {
        Health::Degraded { reasons } => reasons.iter().any(|r| matches!(r, Reason::DiskLow { .. })),
        _ => false,
    };
    let deadline = Instant::now() + Duration::from_secs(if expect { 20 } else { 2 });
    while Instant::now() < deadline && !low(&store) {
        clock.advance(Duration::from_secs(1));
        let _ = store.tick();
        std::thread::sleep(Duration::from_millis(5));
    }
    low(&store)
}

#[test]
fn health_reports_disk_low_between_the_bytes_and_the_configured_share() {
    assert!(disk_low(0.2, true), "150 MB free is under 20 % of 1 GB");
    assert!(!disk_low(0.1, false), "150 MB free is above 10 % of 1 GB");
}

pub(super) fn block_on<F: std::future::Future>(f: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.unpark();
        }
    }
    let mut f = std::pin::pin!(f);
    let waker = std::task::Waker::from(std::sync::Arc::new(Unpark(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    loop {
        if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}
