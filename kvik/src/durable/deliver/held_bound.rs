//! `limits.delivery_memory` (Q-12516): the records the deliverer holds for consumers behind live stay within it over a
//! day of facts, and a consumer far behind still receives each fact once, in order. The consumers route a series of
//! one fact in `SPARSE`, so a catch-up crosses every part of the day while delivering few facts.

use std::future::Future;
use std::task::{Context, Poll, Wake};

use super::*;
use crate::consume::{DeliveryKind, Funnel, Select, Start};
use crate::env::ManualClock;
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::time::Timestamp;
use crate::types::{Reading, SeriesId, Value};
use crate::{Store, StoreConfig};

mod bytes;
mod generation;

const T0: i64 = 1_767_225_600_000_000_000;
const S: i64 = 1_000_000_000;
const DAY: i64 = 86_400;
const BOUND: u64 = 64 << 10;
const SPARSE: i64 = 100;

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

fn config(env: &Env, dir: &str) -> StoreConfig {
    let mut c = StoreConfig::new(dir, "Etc/UTC")
        .create_if_missing(true)
        .env(env.clone());
    c.log.min_sync_interval = std::time::Duration::ZERO;
    c.limits.delivery_memory = BOUND;
    c
}

fn open(env: &Env, dir: &str) -> Store {
    open_with(env, dir, |_| {})
}

fn open_with(env: &Env, dir: &str, f: impl FnOnce(&mut StoreConfig)) -> Store {
    let mut c = config(env, dir);
    f(&mut c);
    let s = block_on(Store::open(c)).unwrap();
    let spec = SeriesSpec::new(
        "a/b/one",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    );
    block_on(s.define_series(spec.clone())).unwrap();
    block_on(s.define_series(SeriesSpec {
        name: "a/b/two".into(),
        ..spec
    }))
    .unwrap();
    s
}

fn emit(s: &Store, from: i64, to: i64) {
    for chunk in (from..to).collect::<Vec<i64>>().chunks(1_000) {
        let rs: Vec<Reading> = chunk
            .iter()
            .flat_map(|&k| {
                let t = Timestamp(T0 + k * S);
                let sparse =
                    (k % SPARSE == 0).then(|| Reading::new(SeriesId(2), t, Value::F64(0.0)));
                std::iter::once(Reading::new(SeriesId(1), t, Value::F64(k as f64))).chain(sparse)
            })
            .collect();
        block_on(s.emit(&rs)).unwrap();
    }
}

/// Takes what is acknowledged and returns the most bytes of records held at once since the open.
fn held_peak(s: &Store) -> u64 {
    let hub = s.writer().unwrap().hub.clone().unwrap();
    hub.run_quiet(|d, c| {
        d.pump(c);
        d.held_peak as u64 * RECORD_BYTES
    })
}

fn drain(c: &mut crate::Consumer) -> Vec<(u64, i64)> {
    let mut got = Vec::new();
    while let Some(d) = c.try_next().unwrap() {
        if let DeliveryKind::Fact(f) = &d.kind {
            got.push((f.position.sequence, f.t.0));
        }
        block_on(c.confirm(d.id)).unwrap();
    }
    got
}

fn each_once_in_order(got: &[(u64, i64)], from: i64, to: i64) {
    assert!(got.windows(2).all(|w| w[0].0 < w[1].0));
    let ts: Vec<i64> = got.iter().map(|g| g.1).collect();
    let want: Vec<i64> = (from..to)
        .filter(|k| k % SPARSE == 0)
        .map(|k| T0 + k * S)
        .collect();
    assert_eq!(ts, want);
}

fn route(s: &Store) -> crate::Consumer {
    let c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![SeriesId(2)])))).unwrap();
    c
}

#[test]
fn a_day_taken_with_no_consumer_holds_records_within_the_bound() {
    let env = Env::test(ManualClock::new(Timestamp(T0 + 2 * DAY * S)));
    let s = open(&env, "held-bound-quiet");
    emit(&s, 0, DAY);
    let peak = held_peak(&s);
    assert!(peak <= BOUND, "{peak} bytes held");
    let cap = intake::cap_of(BOUND);
    let kept = s
        .writer()
        .unwrap()
        .hub
        .clone()
        .unwrap()
        .run_quiet(|d, _| d.items.len());
    assert_eq!((peak / RECORD_BYTES) as usize, cap - cap / 4);
    assert!(kept <= cap - cap / 4);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_day_behind_an_unconfirmed_consumer_holds_within_the_bound_and_is_delivered_once_in_order() {
    let env = Env::test(ManualClock::new(Timestamp(T0 + 2 * DAY * S)));
    // A queue of a few facts puts the consumer behind early, at positions the bound then lets go.
    let s = open_with(&env, "held-bound-live", |c| c.limits.consumer_queue = 16);
    let mut c = route(&s);
    emit(&s, 0, DAY);
    let peak = held_peak(&s);
    assert!(peak <= BOUND, "{peak} bytes held");
    each_once_in_order(&drain(&mut c), 0, DAY);
    let peak = held_peak(&s);
    assert!(peak <= BOUND, "{peak} bytes held while catching up");
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_consumer_a_day_behind_at_the_open_catches_up_within_the_bound_once_in_order() {
    let env = Env::test(ManualClock::new(Timestamp(T0 + 2 * DAY * S)));
    let dir = "held-bound-resume";
    let s = open(&env, dir);
    let mut c = route(&s);
    emit(&s, 0, SPARSE + 1);
    each_once_in_order(&drain(&mut c), 0, SPARSE + 1);
    drop(c);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = block_on(Store::open(config(&env, dir))).unwrap();
    emit(&s, SPARSE + 1, DAY);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = block_on(Store::open(config(&env, dir))).unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    each_once_in_order(&drain(&mut c), SPARSE + 1, DAY);
    let peak = held_peak(&s);
    assert!(peak <= BOUND, "{peak} bytes held");
    block_on(s.shutdown()).unwrap();
}

/// Until the derived files' start work has ended, before which a stop writes no series directory (`format.md` A.18):
/// the run's first status file follows it.
fn started(env: &Env, dir: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let status = kvik_log::directory::Family::Status;
    while kvik_log::directory::generations(&*env.fs, dir.as_ref(), status).is_empty() {
        assert!(std::time::Instant::now() < deadline, "no status file");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// `Env::delivery_records`, without which the tests that set it would hold the default at a seeded start.
#[test]
fn a_seeded_start_holds_the_records_the_environment_gives() {
    let env = Env::test(ManualClock::new(Timestamp(T0 + 2 * DAY * S)));
    let dir = "held-bound-seeded";
    let s = open(&env, dir);
    emit(&s, 0, DAY);
    started(&env, dir);
    block_on(s.shutdown()).unwrap();
    let s = open_with(&env, dir, |c| c.env.delivery_records = Some(100));
    assert!(s.stats().ingest.start_seeded);
    let hub = s.writer().unwrap().hub.clone().unwrap();
    assert_eq!(hub.run_quiet(|d, _| d.items_cap), 100);
}

#[test]
fn a_record_counts_224_bytes_of_the_bound() {
    assert_eq!(intake::cap_of(64 << 20), (64 << 20) / 224);
    assert_eq!(intake::cap_of(64 << 10), 292);
}

/// Batches of one label change each, which leave no record but where they end.
fn labels(s: &Store, n: usize) {
    use kvik_log::entries::{Label, LabelOp};
    for k in 0..n {
        let label = Entry::Label(Label {
            id: 1,
            from: None,
            items: vec![("k".into(), LabelOp::Set(format!("v{k}")))],
        });
        s.writer().unwrap().commit_given(label).unwrap();
    }
}

#[test]
fn where_batches_end_counts_in_the_bound_on_the_records_held() {
    const N: usize = 50;
    let env = Env::test(ManualClock::new(Timestamp(T0 + 2 * DAY * S)));
    let s = open_with(&env, "held-bound-ends", |c| {
        c.env.delivery_records = Some(N)
    });
    let c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::All))).unwrap();
    // One unconfirmed at the start keeps what follows held.
    emit(&s, 0, 1);
    labels(&s, 4 * N);
    let hub = s.writer().unwrap().hub.clone().unwrap();
    let held = hub.run_quiet(|d, c| {
        d.pump(c);
        d.items.len()
    });
    assert!((N / 4..=N).contains(&held), "{held} held of {N}");
    drop(c);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_catch_up_with_only_batch_ends_left_is_over() {
    let env = Env::test(ManualClock::new(Timestamp(T0 + 2 * DAY * S)));
    let s = open_with(&env, "held-bound-ends-left", |c| {
        c.limits.consumer_queue = 4
    });
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![SeriesId(1)])))).unwrap();
    emit(&s, 0, 5);
    labels(&s, 3);
    let catching_up = || s.consumer_stats("c").unwrap().catching_up;
    s.tick().unwrap();
    assert!(catching_up(), "the queue is over its bound");
    // The second is handed out after the queue is filled again.
    for _ in 0..2 {
        let d = c.try_next().unwrap().unwrap();
        block_on(c.confirm(d.id)).unwrap();
    }
    assert!(!catching_up(), "the last fact is queued");
    drop(c);
    block_on(s.shutdown()).unwrap();
}

fn log_reads(s: &Store) -> u64 {
    let hub = s.writer().unwrap().hub.clone().unwrap();
    hub.run_quiet(|d, c| {
        d.pump(c);
        d.slow.get()
    })
}

fn drain_series(c: &mut crate::Consumer, series: SeriesId) -> Vec<i64> {
    let mut got = Vec::new();
    let mut last = 0;
    while let Some(d) = c.try_next().unwrap() {
        if let DeliveryKind::Fact(f) = &d.kind {
            assert!(f.position.sequence > last);
            last = f.position.sequence;
            if f.series == series {
                got.push((f.t.0 - T0) / S);
            }
        }
        block_on(c.confirm(d.id)).unwrap();
    }
    got
}

/// Q-12556: one side read is kept across polls, so a catch-up reads each chunk of the log about once.
#[test]
fn a_dense_catch_up_past_the_bound_reads_each_chunk_of_the_log_about_once() {
    const N: i64 = 20_000;
    let env = Env::test(ManualClock::new(Timestamp(T0 + 2 * DAY * S)));
    // A chunk outlasts a queue's refill, so each refill reads again unless the read is kept.
    let s = open_with(&env, "held-bound-dense", |c| c.limits.consumer_queue = 16);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![SeriesId(1)])))).unwrap();
    emit(&s, 0, N);
    let before = log_reads(&s);
    assert_eq!(
        drain_series(&mut c, SeriesId(1)),
        (0..N).collect::<Vec<_>>()
    );
    let reads = log_reads(&s) - before;
    let positions = (N + N / SPARSE) as u64;
    let chunk = (intake::cap_of(BOUND) / 4) as u64;
    assert!(
        reads <= positions.div_ceil(chunk) + 2,
        "{reads} reads of the log for {positions} positions"
    );
    block_on(s.shutdown()).unwrap();
}

/// A route added while the consumer is far behind is met in a read from the log and applies from its position.
#[test]
fn a_route_added_while_far_behind_applies_from_its_position_in_a_read_from_the_log() {
    const H: i64 = 5_000;
    let env = Env::test(ManualClock::new(Timestamp(T0 + 2 * DAY * S)));
    let s = open_with(&env, "held-bound-route", |c| c.limits.consumer_queue = 16);
    let mut c = route(&s);
    emit(&s, 0, H);
    block_on(c.route(Funnel::facts(Select::Ids(vec![SeriesId(1)])))).unwrap();
    emit(&s, H, 2 * H);
    let mut ones = Vec::new();
    let mut twos = Vec::new();
    let mut last = 0;
    while let Some(d) = c.try_next().unwrap() {
        if let DeliveryKind::Fact(f) = &d.kind {
            assert!(f.position.sequence > last);
            last = f.position.sequence;
            let k = (f.t.0 - T0) / S;
            if f.series == SeriesId(1) {
                ones.push(k)
            } else {
                twos.push(k)
            }
        }
        block_on(c.confirm(d.id)).unwrap();
    }
    assert_eq!(ones, (H..2 * H).collect::<Vec<_>>());
    assert_eq!(
        twos,
        (0..2 * H).filter(|k| k % SPARSE == 0).collect::<Vec<_>>()
    );
    block_on(s.shutdown()).unwrap();
}

/// Q-12516: with no consumer each batch is let go once taken, so a bound above a batch is never filled.
#[test]
fn a_backlog_taken_with_no_consumer_holds_at_most_one_batch() {
    let env = Env::test(ManualClock::new(Timestamp(T0 + 2 * DAY * S)));
    let s = open_with(&env, "held-bound-batch", |c| {
        c.limits.delivery_memory = 4 << 20
    });
    emit(&s, 0, 20_000);
    let batch = 1_000 + 1_000 / SPARSE as u64;
    let peak = held_peak(&s) / RECORD_BYTES;
    assert!(peak <= batch, "{peak} records held");
    block_on(s.shutdown()).unwrap();
}

/// Q-12556: two consumers far behind at different positions share the one kept read; each still gets every fact once,
/// in order, and each read of the log buys at least half a queue of deliveries.
#[test]
fn two_consumers_far_behind_apart_each_get_every_fact_once_in_order_at_half_a_queue_a_read() {
    const N: i64 = 6_000;
    const QUEUE: u64 = 16;
    let env = Env::test(ManualClock::new(Timestamp(T0 + 2 * DAY * S)));
    let s = open_with(&env, "held-bound-two", |c| {
        c.limits.consumer_queue = QUEUE as usize
    });
    let mut cs: Vec<crate::Consumer> = ["a", "b"]
        .into_iter()
        .map(|n| {
            let c = block_on(s.consumer(n, Start::Now, Select::None)).unwrap();
            block_on(c.route(Funnel::facts(Select::Ids(vec![SeriesId(1)])))).unwrap();
            c
        })
        .collect();
    emit(&s, 0, N);
    let before = log_reads(&s);
    let mut got = [Vec::new(), Vec::new()];
    let mut done = [false, false];
    while !done.iter().all(|d| *d) {
        // `a` takes two for each of `b`'s, so their positions part.
        for (i, polls) in [(0, 2), (1, 1)] {
            for _ in 0..polls {
                match cs[i].try_next().unwrap() {
                    Some(d) => {
                        if let DeliveryKind::Fact(f) = &d.kind {
                            got[i].push((f.t.0 - T0) / S);
                        }
                        block_on(cs[i].confirm(d.id)).unwrap();
                    }
                    None => done[i] = true,
                }
            }
        }
    }
    for g in &got {
        assert_eq!(*g, (0..N).collect::<Vec<_>>());
    }
    let reads = log_reads(&s) - before;
    assert!(
        reads <= 2 * N as u64 / (QUEUE / 2),
        "{reads} reads of the log for {N} facts to each of two consumers"
    );
    block_on(s.shutdown()).unwrap();
}

/// Q-12596: a rewrite drops the kept side read: a route it voids, held in that read, never applies.
#[test]
fn a_rewrite_while_far_behind_past_the_bound_drops_the_kept_read_and_the_voided_route_in_it() {
    let env = Env::test(ManualClock::new(Timestamp(T0 + 2 * DAY * S)));
    let s = open_with(&env, "held-bound-void", |c| c.limits.consumer_queue = 16);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![SeriesId(1)])))).unwrap();
    emit(&s, 0, 40);
    block_on(c.route(Funnel::facts(Select::Ids(vec![SeriesId(2)])))).unwrap();
    emit(&s, 40, 1_000);
    let hub = s.writer().unwrap().hub.clone().unwrap();
    // Taken until a kept read holds the second route.
    let mut got = Vec::new();
    let route = loop {
        let d = c.try_next().unwrap().expect("far behind");
        if let DeliveryKind::Fact(f) = &d.kind {
            got.push((f.series, (f.t.0 - T0) / S));
        }
        block_on(c.confirm(d.id)).unwrap();
        let kept = hub.run_quiet(|d, _| {
            let last = d.entries.keys().next_back().copied().unwrap();
            let side = d.side.as_ref()?;
            side.holds(last).then_some(last)
        });
        if let Some(p) = kept {
            break p;
        }
    };
    hub.run_quiet(|d, _| d.void(before(route)));
    // Taken past the bound before the next poll, so the consumer's position is again read from the log.
    emit(&s, 1_000, 2_000);
    hub.run_quiet(|d, c| {
        d.pump(c);
        assert!(d.items_from > route, "the bound let go of the rewrite");
    });
    while let Some(d) = c.try_next().unwrap() {
        if let DeliveryKind::Fact(f) = &d.kind {
            got.push((f.series, (f.t.0 - T0) / S));
        }
        block_on(c.confirm(d.id)).unwrap();
    }
    let want: Vec<_> = (0..2_000).map(|k| (SeriesId(1), k)).collect();
    assert_eq!(got, want);
    block_on(s.shutdown()).unwrap();
}
