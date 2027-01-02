use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::task::{Context, Poll, Wake};

use super::*;
use crate::durable::clock::Clocks;
use crate::env::{Env, ManualClock};
use crate::{Store, StoreConfig};

const T0: i64 = 1_767_225_600_000_000_000;

fn block_on<F: Future>(f: F) -> F::Output {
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

fn p(sequence: u64) -> LogPos {
    LogPos {
        generation: 0,
        sequence,
    }
}

/// The deliverer of a new store in `dir`.
fn opened(dir: &str, env: &Env, clocks: &Clocks) -> Deliverer {
    let s = block_on(Store::open(
        StoreConfig::new(dir, "Etc/UTC")
            .create_if_missing(true)
            .env(env.clone()),
    ))
    .unwrap();
    block_on(s.shutdown()).unwrap();
    let store_id = kvik_log::store::StoreDir::open(env.fs.clone(), Path::new(dir), None)
        .unwrap()
        .descriptor()
        .store_id;
    Deliverer::open(
        Path::new(dir),
        env,
        clocks,
        store_id,
        4_096,
        64,
        usize::MAX,
        Arc::default(),
        None,
        0,
        None,
        Default::default(),
    )
    .unwrap()
}

#[test]
fn a_range_recorded_lost_never_raises_the_reset_point_at_its_end() {
    let env = Env::test(ManualClock::new(Timestamp(T0)));
    let clocks = Clocks::new(env.clock.clone());
    let mut d = opened("recorded-resets", &env, &clocks);
    d.resets.insert(p(9), p(3));
    d.resets.insert(p(12), p(11));
    d.latch.note_recorded(p(6), p(9));
    d.latch.note_recorded(p(11), p(12));
    d.take_recorded(p(20));
    assert_eq!(d.resets, [(p(9), p(3)), (p(12), p(10))].into());
}

/// Q-10448: a consumer behind the kept log, with two reset points between its cursor and the head and one below it,
/// is sent one `CursorBehindLog` resync that forgets above the lower of the two and opens a reset.
#[test]
fn a_consumer_behind_the_log_forgets_above_the_lowest_reset_point_it_has_not_passed() {
    let env = Env::test(ManualClock::new(Timestamp(T0)));
    let dir = "behind-log-resets";
    let clocks = Clocks::new(env.clock.clone());
    let mut d = opened(dir, &env, &clocks);
    d.resets.insert(p(2), p(1));
    d.resets.insert(p(5), p(4));
    d.resets.insert(p(8), p(3));
    d.consumers.entry("c".into()).or_default().behind = Some(p(4));
    let ctx = Ctx {
        watch: None,
        bound: None,
        fault: None,
        env: &env,
        dir: Path::new(dir),
        clocks: &clocks,
        now: T0,
        wall: T0,
        mono: 0,
    };
    d.behind_log("c", &ctx);
    let resyncs: Vec<_> = d.consumers["c"]
        .queue
        .iter()
        .filter_map(|q| match q {
            Pend::Resync {
                cause,
                forget_above,
                reset,
                ..
            } => Some((*cause, *forget_above, *reset)),
            _ => None,
        })
        .collect();
    assert_eq!(resyncs, [(ResyncCause::CursorBehindLog, Some(p(3)), true)]);
}
