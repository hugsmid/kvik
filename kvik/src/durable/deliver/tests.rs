use std::path::Path;
use std::sync::Mutex;

use kvik_log::content::Item;
use kvik_log::entries::Entry;
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::lease::LeaseSlot;
use kvik_log::manifest::LossCause;
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::{Clock, Log, LogWriter, SystemClock, WriterConfig};

use super::opening::kept_resets;
use super::*;

#[derive(Debug, Default)]
struct Manual(Mutex<Duration>);

impl Clock for Manual {
    fn monotonic(&self) -> Duration {
        *self.0.lock().unwrap()
    }
    fn wall(&self) -> i64 {
        1_767_225_600_000_000_000
    }
}

fn counter(fs: &MemFs, r: &LogReader) -> u64 {
    let f = fs.open(r.lease_path(), OpenMode::Read).unwrap();
    let mut b = vec![0u8; 4_096];
    let n = f.read_at(&mut b, 0).unwrap();
    LeaseSlot::decode_file(&b[..n], &[1; 16])
        .unwrap()
        .refresh_counter
}

#[test]
fn a_reader_at_the_writers_durable_position_only_renews_its_lease_when_due() {
    let fs = MemFs::new();
    let new = NewStore {
        store_id: [1; 16],
        created_at: 0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "test".into(),
    };
    let store = StoreDir::open(Arc::new(fs.clone()), Path::new("s"), Some(&new)).unwrap();
    let w = LogWriter::open(
        store,
        WriterConfig::default(),
        Some([2; 16]),
        Duration::ZERO,
        0,
    )
    .unwrap();
    let log = Log::start(w, Arc::new(SystemClock::default())).unwrap();
    let alias = |id| {
        vec![Item::from(Entry::Alias {
            id,
            name: format!("a{id}"),
        })]
    };
    log.submit(alias(1)).unwrap().wait().unwrap();
    let clock = Arc::new(Manual::default());
    let mut cfg = kvik_log::reader::ReaderConfig::new(
        "s",
        Arc::new(fs.clone()),
        clock.clone(),
        Some([2; 16]),
        [7; 16],
    );
    cfg.lease_refresh = Duration::from_secs(2);
    let mut r = LogReader::open(cfg).unwrap();
    assert_eq!(read_new(&mut r, None).unwrap().unwrap().events.len(), 1);
    let at = counter(&fs, &r);
    let durable = log.stats().durable;
    assert!(read_new(&mut r, Some(durable)).unwrap().is_none());
    assert_eq!(counter(&fs, &r), at);
    *clock.0.lock().unwrap() += Duration::from_millis(1_100);
    assert!(read_new(&mut r, Some(durable)).unwrap().is_none());
    assert_eq!(
        counter(&fs, &r),
        at + 1,
        "renewed once half of lease_refresh passed"
    );
    log.submit(alias(2)).unwrap().wait().unwrap();
    let u = read_new(&mut r, Some(log.stats().durable))
        .unwrap()
        .unwrap();
    assert_eq!(u.events.len(), 1);
    assert_eq!(
        counter(&fs, &r),
        at + 1,
        "a refresh writes the lease only when its epoch changes or half of lease_refresh passed"
    );
    *clock.0.lock().unwrap() += Duration::from_millis(1_100);
    log.submit(alias(3)).unwrap().wait().unwrap();
    assert!(
        read_new(&mut r, Some(log.stats().durable))
            .unwrap()
            .is_some()
    );
    assert_eq!(counter(&fs, &r), at + 2);
    log.shutdown().unwrap();
}

mod bounded {
    use std::future::Future;
    use std::task::{Context, Poll, Wake};

    use super::*;
    use crate::durable::history::WINDOW_FACTS;
    use crate::env::ManualClock;
    use crate::series::{ChangedAtKind, Kind, SeriesSpec, ValueType};
    use crate::time::Timestamp;
    use crate::types::{Quality, Reading, SeriesId, Value};
    use crate::{Store, StoreConfig};

    const T0: i64 = 1_767_225_600_000_000_000;
    const S: i64 = 1_000_000_000;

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

    fn gauge(name: &str) -> SeriesSpec {
        SeriesSpec::new(
            name,
            Kind::Gauge {
                value: ValueType::F64,
            },
            "W",
        )
    }

    /// A manual clock whose next wall-clock read, once armed, takes its value, reports it and then waits to be let go:
    /// the pause between a clock read and what follows it.
    #[derive(Debug)]
    struct Paused {
        clock: ManualClock,
        armed: std::sync::atomic::AtomicBool,
        read: std::sync::mpsc::SyncSender<()>,
        go: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl crate::env::Clock for Paused {
        fn wall(&self) -> Timestamp {
            let v = crate::env::Clock::wall(&self.clock);
            if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let _ = self.read.try_send(());
                let _ = self.go.lock().unwrap().recv();
            }
            v
        }
        fn monotonic(&self) -> crate::env::Monotonic {
            crate::env::Clock::monotonic(&self.clock)
        }
        fn synchronised(&self) -> bool {
            crate::env::Clock::synchronised(&self.clock)
        }
    }

    /// A call that waits for the deliverer while the clock moves acts at the time after its wait: a condition runner
    /// created with a time from before the wait would fire early.
    #[test]
    fn a_call_that_waits_for_the_deliverer_acts_at_the_time_after_its_wait() {
        let (mut env, dir) = store();
        let clock = ManualClock::new(Timestamp(T0 + 7_200 * S));
        let (read_tx, read_rx) = std::sync::mpsc::sync_channel(1);
        let (go_tx, go_rx) = std::sync::mpsc::sync_channel(1);
        let paused = Arc::new(Paused {
            clock: clock.clone(),
            armed: std::sync::atomic::AtomicBool::new(false),
            read: read_tx,
            go: Mutex::new(go_rx),
        });
        env.clock = paused.clone();
        let d = open(&env, dir);
        let clocks = Arc::new(Clocks::new(env.clock.clone()));
        let hub = Hub::new(d, env.clone(), Path::new(dir), clocks);
        let held = hub.hold();
        paused
            .armed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let h = hub.clone();
        let call = std::thread::spawn(move || h.run_quiet(|_, c| c.wall));
        // A call that reads the clock before it takes the deliverer is paused in that read now, its value taken; one
        // that reads it after cannot have read it yet, and the wait only bounds how long this test gives the first.
        let _read_early = read_rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .is_ok();
        clock.advance(std::time::Duration::from_secs(2_602));
        go_tx.send(()).unwrap();
        drop(held);
        let wall = call.join().unwrap();
        assert_eq!(
            wall,
            clock.wall().0,
            "the call acted with a clock read before it waited"
        );
    }

    /// A store holding two hours of one reading a second on a gauge (1), a versioned series (2) and a gauge (3) whose
    /// readings after its first are bad; then late versions of series 2 at `T0 + 10 s`, below every window.
    fn store() -> (Env, &'static str) {
        let clock = ManualClock::new(Timestamp(T0 + 7_200 * S));
        let env = Env::test(clock);
        let dir = "bounded-deliverer";
        let s = block_on(Store::open(
            StoreConfig::new(dir, "Etc/UTC")
                .create_if_missing(true)
                .env(env.clone()),
        ))
        .unwrap();
        for spec in [
            gauge("a/b/one"),
            gauge("a/b/two").versioned(ChangedAtKind::Version),
            gauge("a/b/three"),
        ] {
            block_on(s.define_series(spec)).unwrap();
        }
        for chunk in (0..7_200).collect::<Vec<i64>>().chunks(600) {
            let mut readings = Vec::new();
            for &k in chunk {
                let t = Timestamp(T0 + k * S);
                let three = if k == 0 { 3.0 } else { f64::NAN };
                readings.extend([
                    Reading::new(SeriesId(1), t, Value::F64(k as f64)),
                    Reading {
                        changed_at: Some(5),
                        ..Reading::new(SeriesId(2), t, Value::F64(k as f64))
                    },
                    Reading::new(SeriesId(3), t, Value::F64(three)).with_quality(Quality::Good),
                ]);
            }
            block_on(s.emit(&readings)).unwrap();
        }
        for c in [3, 9] {
            let r = Reading {
                changed_at: Some(c),
                ..Reading::new(SeriesId(2), Timestamp(T0 + 10 * S), Value::F64(c as f64))
            };
            block_on(s.emit(&[r])).unwrap();
        }
        block_on(s.shutdown()).unwrap();
        (env, dir)
    }

    fn open(env: &Env, dir: &str) -> Deliverer {
        let clocks = Clocks::new(env.clock.clone());
        // The store's own id: a manifest under another id is unreadable (Q-4441).
        let store_id = kvik_log::store::StoreDir::open(env.fs.clone(), Path::new(dir), None)
            .unwrap()
            .descriptor()
            .store_id;
        Deliverer::open(
            Path::new(dir),
            env,
            &clocks,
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

    /// Q-11805: a region read again after a device read found the segment whole is a loss found anew.
    #[test]
    fn a_region_met_again_after_its_withdrawal_reaches_the_latch_from_the_deliverer() {
        use kvik_log::reader::ReadEvent;
        use kvik_log::scan::{InvalidRegion, LossCause};
        let (env, dir) = store();
        let mut d = open(&env, dir);
        let region = || ReadEvent::Corruption {
            file_id: 1,
            generation: 0,
            earlier: false,
            through: None,
            region: InvalidRegion {
                start: 64,
                end: 128,
                last_sequence_before: Some(1),
                first_sequence_after: Some(4),
                cause: LossCause::Corruption,
            },
        };
        let at = LogPos {
            generation: 0,
            sequence: 10,
        };
        d.take_events(vec![region()], at);
        assert_eq!(d.latch.found().len(), 1);
        d.latch.withdraw(1);
        assert!(d.latch.found().is_empty());
        d.take_events(vec![region()], at);
        assert_eq!(d.latch.found().len(), 1);
    }

    /// Q-13249: no other void comes to a store that runs, which holds its lock.
    #[test]
    fn a_running_deliverer_keeps_what_it_took_at_a_void_for_damage_and_at_no_other() {
        use kvik_log::reader::{ReadEvent, VoidCause};
        let (env, dir) = store();
        let mut d = open(&env, dir);
        let head = d.head;
        let void = |above, cause| vec![ReadEvent::Void { above, cause }];
        let low = LogPos {
            sequence: head.sequence - 5,
            ..head
        };
        let recovery = VoidCause::Recovery { entry: low };
        d.queue_events(void(low, VoidCause::Rewritten));
        assert_eq!(d.head, head);
        // A start's entry, met again on the way.
        d.queue_events(void(low, recovery));
        assert_eq!(d.head, head);
        let (from, to) = (head.generation, head.generation + 1);
        d.queue_events(void(LogPos::default(), VoidCause::Generation { from, to }));
        assert_eq!(d.head, LogPos::default());

        let mut d = open(&env, dir);
        d.queue_events(void(low, recovery));
        assert_eq!(d.head, low);

        // One met by the start's own read.
        let mut d = open(&env, dir);
        d.loading = true;
        d.queue_events(void(low, VoidCause::Rewritten));
        assert_eq!(d.head, low);
    }

    /// Q-13249: a batch read and not yet taken counts as read.
    #[test]
    fn a_batch_still_waiting_when_the_reader_goes_back_is_not_queued_again() {
        use kvik_log::content::BatchContent;
        use kvik_log::reader::{ReadBatch, ReadEvent, VoidCause};
        let (env, dir) = store();
        let mut d = open(&env, dir);
        let head = d.head;
        let batch = |sequence| {
            let at = LogPos { sequence, ..head };
            ReadEvent::Batch(ReadBatch {
                file_id: 1,
                offset: 0,
                first: at,
                last: at,
                commit_time: 0,
                content: BatchContent {
                    first_sequence: sequence,
                    received_at: 0,
                    items: Vec::new(),
                },
            })
        };
        let (one, two) = (head.sequence + 1, head.sequence + 2);
        d.queue_events(vec![batch(one)]);
        let void = ReadEvent::Void {
            above: before(head),
            cause: VoidCause::Rewritten,
        };
        d.queue_events(vec![void, batch(one), batch(two)]);
        let waiting: Vec<_> = d.pending.iter().map(|b| b.last.sequence).collect();
        assert_eq!(waiting, [one, two]);

        // After a void that counts, what is read again is taken again.
        let (from, to) = (head.generation, head.generation + 1);
        let generation = ReadEvent::Void {
            above: LogPos::default(),
            cause: VoidCause::Generation { from, to },
        };
        let void = ReadEvent::Void {
            above: before(head),
            cause: VoidCause::Rewritten,
        };
        d.queue_events(vec![void, generation, batch(one)]);
        let waiting: Vec<_> = d.pending.iter().map(|b| b.last.sequence).collect();
        assert_eq!(waiting, [one]);
    }

    #[test]
    fn the_deliverer_holds_its_recent_window_and_reads_older_facts_from_the_log() {
        let (env, dir) = store();
        let d = open(&env, dir);
        // Fifteen minutes of one reading a second, per series.
        assert!(d.recent.held() <= 3 * 901, "{}", d.recent.held());
        assert!(d.recent.held() <= 3 * WINDOW_FACTS);
        let now = T0 + 7_200 * S;
        // Series 3's live-state fact is its first, two hours before the window: found in two reads, the second
        // reaching sixteen times as far back as the first.
        let reads = d.slow.get();
        let live = d.live_fact(3, now).unwrap();
        assert_eq!((live.row.t, live.position.sequence > 0), (T0, true));
        assert_eq!(d.slow.get() - reads, 2);
        assert!(!d.incomplete.get());
        assert_eq!(d.live_fact(1, now).unwrap().row.t, T0 + 7_199 * S);
        // The late versions: 3 was outranked by the version 5 recorded before it, 9 was not.
        let clocks = Clocks::new(env.clock.clone());
        let ctx = Ctx {
            watch: None,
            bound: None,
            fault: None,
            env: &env,
            dir: Path::new(dir),
            clocks: &clocks,
            now,
            wall: now,
            mono: 0,
        };
        let late: Vec<(Option<u64>, bool)> = d
            .facts_between(LogPos::default(), next(d.head), &ctx)
            .unwrap()
            .facts
            .into_iter()
            .filter(|(s, _, _)| s.row.series_id == 2 && s.row.t == T0 + 10 * S)
            .map(|(s, o, u)| {
                assert!(!u);
                (s.row.changed_at, o)
            })
            .collect();
        assert_eq!(late, [(Some(5), false), (Some(3), true), (Some(9), false)]);
        assert!(d.slow.get() > 0);
    }

    #[test]
    fn the_open_builds_no_record_and_holds_none() {
        let (env, dir) = store();
        let d = open(&env, dir);
        assert_eq!(d.records, 0);
        assert!(d.items.is_empty());
        assert_eq!(d.items_from, next(d.head));
        assert!(d.head.sequence > 3 * 7_200);
    }

    /// Q-1201: a consumer not taken in this run pins no records, whatever its cursor; its take reads the log again.
    #[test]
    fn a_consumer_not_taken_in_this_run_holds_no_records() {
        use crate::consume::{Funnel, Select, Start};
        let env = Env::test(ManualClock::new(Timestamp(T0 + 100 * S)));
        let dir = "untaken";
        let config = || {
            StoreConfig::new(dir, "Etc/UTC")
                .create_if_missing(true)
                .env(env.clone())
        };
        let s = block_on(Store::open(config())).unwrap();
        block_on(s.define_series(gauge("a/b/one"))).unwrap();
        let c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
        block_on(c.route(Funnel::facts(Select::All))).unwrap();
        for k in 0..20 {
            let r = Reading::new(SeriesId(1), Timestamp(T0 + k * S), Value::F64(k as f64));
            block_on(s.emit(&[r])).unwrap();
        }
        block_on(s.shutdown()).unwrap();
        drop((c, s));
        let store_id = kvik_log::store::read_descriptor(&*env.fs, Path::new(dir))
            .unwrap()
            .store_id;
        let clocks = Clocks::new(env.clock.clone());
        let mut d = Deliverer::open(
            Path::new(dir),
            &env,
            &clocks,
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
        .unwrap();
        let generation = d.head.generation;
        d.finish(Path::new(dir), &env, generation).unwrap();
        let s = block_on(Store::open(config())).unwrap();
        for k in 20..40 {
            let r = Reading::new(SeriesId(1), Timestamp(T0 + k * S), Value::F64(k as f64));
            block_on(s.emit(&[r])).unwrap();
        }
        let now = T0 + 100 * S;
        let ctx = Ctx {
            watch: None,
            bound: None,
            fault: None,
            env: &env,
            dir: Path::new(dir),
            clocks: &clocks,
            now,
            wall: now,
            mono: 0,
        };
        let head = d.head;
        d.pump(&ctx);
        assert!(d.head > head, "the new facts were taken");
        assert!(d.consumers["c"].cursor < head);
        assert!(!d.consumers["c"].attached);
        assert!(d.items.is_empty(), "{} records held", d.items.len());
        block_on(s.shutdown()).unwrap();
    }

    #[test]
    fn the_deliverer_stores_and_queues_no_label_change() {
        let (env, dir) = store();
        let mut d = open(&env, dir);
        let first = next(d.head);
        let alias = Entry::Alias {
            id: 1,
            name: "a/b/four".into(),
        };
        d.pending.push_back(ReadBatch {
            file_id: 1,
            offset: 0,
            first,
            last: next(first),
            commit_time: 0,
            content: kvik_log::content::BatchContent {
                first_sequence: first.sequence,
                received_at: 0,
                items: vec![
                    Item::from(Entry::Label(kvik_log::entries::Label {
                        id: 1,
                        from: None,
                        items: vec![("k".into(), kvik_log::entries::LabelOp::Remove)],
                    })),
                    Item::from(alias.clone()),
                ],
            },
        });
        let clocks = Clocks::new(env.clock.clone());
        let now = T0 + 7_300 * S;
        d.pump(&Ctx {
            watch: None,
            bound: None,
            fault: None,
            env: &env,
            dir: Path::new(dir),
            clocks: &clocks,
            now,
            wall: now,
            mono: 0,
        });
        assert!(d.pending.is_empty());
        assert!(!d.entries.values().any(Entry::is_label));
        assert_eq!(d.entries.get(&next(first)), Some(&alias));
        assert!(!d.entries.contains_key(&first));
        assert!(!d.items.contains_key(&first));
    }

    #[test]
    fn a_seed_holding_a_label_change_leaves_the_deliverer_without_it() {
        let (env, dir) = store();
        let mut d = open(&env, dir);
        let alias = Entry::Alias {
            id: 1,
            name: "a/b/four".into(),
        };
        let label = Entry::Label(kvik_log::entries::Label {
            id: 1,
            from: None,
            items: vec![("k".into(), kvik_log::entries::LabelOp::Remove)],
        });
        let seed = crate::durable::seed::Seed::of_registry(kvik_log::registry::RegistryFile {
            generation: 0,
            through: 2,
            max_series_id: 0,
            entries: vec![(1, 0, label), (2, 0, alias.clone())],
        });
        d.seed(&seed);
        assert!(!d.entries.values().any(Entry::is_label));
        assert!(d.entries.values().any(|e| *e == alias));
    }

    #[test]
    fn no_registry_file_is_made_while_a_batch_up_to_its_position_waits() {
        let (env, dir) = store();
        let mut d = open(&env, dir);
        let through = d.head;
        assert!(d.registry_file_through(through, through, 0).is_some());
        let waiting = |last: LogPos| ReadBatch {
            file_id: 1,
            offset: 0,
            first: last,
            last,
            commit_time: 0,
            content: kvik_log::content::BatchContent {
                first_sequence: last.sequence,
                received_at: 0,
                items: Vec::new(),
            },
        };
        d.pending.push_back(waiting(through));
        assert!(d.registry_file_through(through, through, 0).is_none());
        d.pending.clear();
        d.pending.push_back(waiting(next(through)));
        assert!(d.registry_file_through(through, through, 0).is_some());
        assert!(d.registry_file_through(next(through), through, 0).is_none());
    }

    #[test]
    fn no_routing_registry_file_is_made_before_the_log_is_taken_up_to_its_position() {
        let (env, dir) = store();
        let mut d = open(&env, dir);
        let clocks = Clocks::new(env.clock.clone());
        let now = T0 + 7_200 * S;
        let ctx = Ctx {
            watch: None,
            bound: None,
            fault: None,
            env: &env,
            dir: Path::new(dir),
            clocks: &clocks,
            now,
            wall: now,
            mono: 0,
        };
        let through = d.head;
        assert!(d.routing_registry_file(&ctx, next(through), 0).is_none());
        assert!(d.routing_registry_file(&ctx, through, 0).is_some());
    }

    #[test]
    fn a_fact_taken_below_the_window_is_judged_outranked_from_the_log() {
        let (env, dir) = store();
        let d = open(&env, dir);
        let read = HashMap::new();
        // Below the window, without the key read: nothing known, so not outranked, and flagged.
        assert_eq!(
            d.outranked((2, T0 + 10 * S), next(d.head), 4, &read),
            (false, true)
        );
        let found = d.read_keys(&[(2, T0 + 10 * S)]);
        let read: HashMap<_, _> = found
            .facts
            .into_iter()
            .map(|(k, f)| (k, (f, false)))
            .collect();
        assert_eq!(
            d.outranked((2, T0 + 10 * S), next(d.head), 4, &read),
            (true, false)
        );
        assert_eq!(
            d.outranked((2, T0 + 10 * S), next(d.head), 9, &read),
            (false, false)
        );
        // Read but not all of it: an outranking fact found is enough; none found is flagged.
        let partial: HashMap<_, _> = read.into_iter().map(|(k, (f, _))| (k, (f, true))).collect();
        assert_eq!(
            d.outranked((2, T0 + 10 * S), next(d.head), 4, &partial),
            (true, false)
        );
        assert_eq!(
            d.outranked((2, T0 + 10 * S), next(d.head), 9, &partial),
            (false, true)
        );
    }

    #[test]
    fn a_read_before_the_window_takes_only_what_has_been_taken() {
        let (env, dir) = store();
        let d = open(&env, dir);
        // A good reading of series 3 arrives below its window after the deliverer last read the log.
        let s = block_on(Store::open(
            StoreConfig::new(dir, "Etc/UTC").env(env.clone()),
        ))
        .unwrap();
        let late = Reading::new(SeriesId(3), Timestamp(T0 + 10 * S), Value::F64(7.0));
        block_on(s.emit(&[late])).unwrap();
        block_on(s.shutdown()).unwrap();
        let live = d.live_fact(3, T0 + 7_200 * S).unwrap();
        assert_eq!(live.row.t, T0, "a fact not yet taken is not yet in force");
    }

    #[test]
    fn a_read_before_the_window_that_fails_marks_the_evaluation_incomplete() {
        let (env, dir) = store();
        let d = open(&env, dir);
        let reader = d.reader.borrow_mut().take();
        assert!(d.live_fact(3, T0 + 7_200 * S).is_none());
        assert!(d.incomplete.get());
        drop(reader);
    }

    fn hourly_avg() -> kvik_log::entries::RouteOperator {
        kvik_log::entries::RouteOperator {
            aggregate: 1,
            width: 3_600 * S,
            state: None,
        }
    }

    #[test]
    fn a_window_whose_log_read_fails_marks_the_evaluation_incomplete() {
        let (env, dir) = store();
        let d = open(&env, dir);
        let reader = d.reader.borrow_mut().take();
        d.window_value(3, &hourly_avg(), T0 + 7_200 * S);
        assert!(d.incomplete.get());
        drop(reader);
    }

    #[test]
    fn after_a_failed_seed_read_the_next_evaluation_is_complete_and_equals_a_fresh_fold() {
        let (env, dir) = store();
        let d = open(&env, dir);
        let now = T0 + 7_200 * S;
        let reader = d.reader.borrow_mut().take();
        d.window_value(1, &hourly_avg(), now);
        assert!(d.incomplete.replace(false));
        *d.reader.borrow_mut() = reader;
        let got = d.window_value(1, &hourly_avg(), now + S);
        assert!(!d.incomplete.get(), "the next evaluation is complete");
        let fresh = open(&env, dir).window_value(1, &hourly_avg(), now + S);
        assert_eq!(got, fresh);
    }

    #[test]
    fn a_void_drops_every_window_fold() {
        let (env, dir) = store();
        let mut d = open(&env, dir);
        d.window_value(3, &hourly_avg(), T0 + 1_800 * S);
        let stats = |d: &Deliverer| d.delivery_stats();
        assert!(stats(&d).window_units > 0);
        let before = d.window_value(3, &hourly_avg(), T0 + 1_800 * S);
        d.void(d.head);
        assert_eq!(
            stats(&d).window_folds,
            0,
            "S1: no fold keeps parameters from before the void"
        );
        assert_eq!(stats(&d).window_units, 0);
        let after = d.window_value(3, &hourly_avg(), T0 + 1_800 * S);
        assert_eq!(after, before);
        let fresh = open(&env, dir).window_value(3, &hourly_avg(), T0 + 1_800 * S);
        assert_eq!(
            after, fresh,
            "the fold seeded after a void equals a fresh deliverer's"
        );
    }

    fn attach_gate_fold(d: &mut Deliverer, name: &str, readings: i64) {
        let core = crate::gates::window_tests::core_holding_a_fold(readings);
        d.consumers.insert(
            name.into(),
            Rt {
                gates: Some(super::super::gates::GateRun::new(core)),
                ..Rt::default()
            },
        );
    }

    #[test]
    fn a_gate_run_s_fold_counts_in_the_budget_and_is_shed() {
        let (env, dir) = store();
        let mut d = open(&env, dir);
        attach_gate_fold(&mut d, "g", 8);
        let gate = d.fold_bytes();
        assert!(gate > 0, "a gate run's fold counts in the budget");
        let st = d.delivery_stats();
        assert_eq!(
            (st.window_folds, st.window_bytes),
            (1, gate as u64),
            "Q-9771"
        );
        assert!(st.window_units > 0);
        d.window_budget = gate - 1;
        d.keep_window_budget();
        assert_eq!(d.window_shed, 1);
        assert_eq!(d.fold_bytes(), 0);
        assert_eq!(
            d.consumers["g"].gates.as_ref().unwrap().core.window_bytes(),
            0
        );
    }

    #[test]
    fn the_largest_fold_of_either_set_is_shed() {
        for gate_larger in [true, false] {
            let (env, dir) = store();
            let mut d = open(&env, dir);
            let narrow = kvik_log::entries::RouteOperator {
                width: 300 * S,
                ..hourly_avg()
            };
            d.window_value(
                1,
                &(if gate_larger { narrow } else { hourly_avg() }),
                T0 + 7_200 * S,
            );
            let funnel = d.fold_bytes();
            attach_gate_fold(&mut d, "g", if gate_larger { 3_600 } else { 2 });
            let gate = d.fold_bytes() - funnel;
            assert_eq!(gate > funnel, gate_larger, "{gate} {funnel}");
            assert!(d.shed_largest());
            let left = d.fold_bytes();
            assert_eq!(left, if gate_larger { funnel } else { gate });
        }
    }

    #[test]
    fn a_shed_funnel_pair_dropped_and_routed_again_is_held_again() {
        let (env, dir) = store();
        let mut d = open(&env, dir);
        let now = T0 + 7_200 * S;
        d.window_value(1, &hourly_avg(), now);
        assert!(d.shed_largest());
        d.window_value(1, &hourly_avg(), now);
        assert_eq!(d.fold_bytes(), 0);
        d.folds.get_mut().retain(&std::collections::BTreeSet::new());
        d.window_value(1, &hourly_avg(), now);
        assert!(
            d.fold_bytes() > 0,
            "a shed mark lasts until the pair's references change"
        );
    }

    #[test]
    fn a_narrow_fold_with_recent_at_its_floor_reads_the_facts_only_at_seed() {
        let (env, dir) = store();
        let mut d = open(&env, dir);
        let narrow = kvik_log::entries::RouteOperator {
            width: 300 * S,
            ..hourly_avg()
        };
        let now = T0 + 7_200 * S;
        d.window_value(1, &narrow, now);
        d.window_budget = 2 * d.fold_bytes();
        d.keep_window_budget();
        assert_eq!(d.window_shed, 0);
        assert_eq!(
            d.recent.budget(),
            d.window_budget / 2,
            "Recent sits at its floor"
        );
        let reopens = d.folds.borrow().reopens;
        d.window_value(1, &narrow, now + S);
        d.window_value(1, &narrow, now + 2 * S);
        assert_eq!(d.folds.borrow().reopens, reopens);
    }

    #[test]
    fn a_shed_fold_reads_the_same_value_from_the_facts_and_is_counted() {
        let (env, dir) = store();
        let mut d = open(&env, dir);
        let now = T0 + 7_200 * S;
        let held = d.window_value(1, &hourly_avg(), now);
        assert!(d.fold_bytes() > 0);
        let folds = d.fold_bytes();
        assert!(d.recent.bytes() > folds, "{} {folds}", d.recent.bytes());
        d.window_budget = folds + folds / 2;
        d.keep_window_budget();
        assert_eq!(d.window_shed, 1);
        assert_eq!(
            d.fold_bytes(),
            0,
            "a shed fold is not counted in the budget"
        );
        for _ in 0..2 {
            let (slow, reopens) = (d.slow.get(), d.folds.borrow().reopens);
            assert_eq!(d.window_value(1, &hourly_avg(), now), held);
            assert!(
                d.slow.get() > slow,
                "each read of a shed fold reads the log"
            );
            assert!(d.folds.borrow().reopens > reopens);
        }
        assert_eq!(d.fold_bytes(), 0, "a shed fold stays shed");
        assert_eq!(d.delivery_stats().window_shed, 1);
    }

    #[test]
    fn recent_yields_to_the_folds_down_to_half_the_budget_and_no_further() {
        let (env, dir) = store();
        let mut d = open(&env, dir);
        d.window_value(1, &hourly_avg(), T0 + 7_200 * S);
        let folds = d.fold_bytes();
        let recent = d.recent.bytes();
        // Room for the fold if `Recent` gives up a little: it yields and nothing is shed.
        d.window_budget = recent + folds - 1;
        d.keep_window_budget();
        assert_eq!(d.window_shed, 0);
        assert_eq!(d.recent.budget(), recent - 1);
        assert!(d.recent.bytes() < recent);
        // A fold larger than half the budget: `Recent` keeps its floor and the fold is shed.
        assert!(d.recent.bytes() > folds);
        d.window_budget = folds + folds / 2;
        d.keep_window_budget();
        assert_eq!(d.window_shed, 1);
        assert_eq!(d.recent.budget(), d.window_budget);
        assert!(d.recent.bytes() <= d.window_budget);
    }

    #[test]
    fn the_fold_holding_the_most_bytes_is_shed_first() {
        let (env, dir) = store();
        let mut d = open(&env, dir);
        let now = T0 + 7_200 * S;
        let narrow = kvik_log::entries::RouteOperator {
            width: 300 * S,
            ..hourly_avg()
        };
        d.window_value(1, &narrow, now);
        let small = d.fold_bytes();
        d.window_value(1, &hourly_avg(), now);
        assert!(d.fold_bytes() > 2 * small);
        assert!(d.shed_largest());
        assert_eq!(d.fold_bytes(), small, "the narrow fold is still held");
    }

    #[test]
    fn a_fold_within_the_budget_is_not_shed() {
        let (env, dir) = store();
        let mut d = open(&env, dir);
        d.window_value(1, &hourly_avg(), T0 + 7_200 * S);
        d.window_budget = d.recent.bytes() + d.fold_bytes();
        d.keep_window_budget();
        assert_eq!((d.window_shed, d.recent.budget()), (0, d.recent.bytes()));
        assert!(d.fold_bytes() > 0);
    }

    #[test]
    fn a_consumer_resumes_over_several_parts_of_the_log_receiving_each_fact_once_in_order() {
        use crate::consume::{DeliveryKind, Funnel, Select, Start};
        let env = Env::test(ManualClock::new(Timestamp(T0 + 40_000 * S)));
        let dir = "resume-parts";
        let config = || {
            let mut c = StoreConfig::new(dir, "Etc/UTC")
                .create_if_missing(true)
                .env(env.clone());
            c.log.min_sync_interval = std::time::Duration::ZERO;
            c
        };
        let emit = |s: &Store, from: i64, to: i64| {
            for chunk in (from..to).collect::<Vec<i64>>().chunks(1_000) {
                let rs: Vec<Reading> = chunk
                    .iter()
                    .flat_map(|&k| {
                        (1..=2).map(move |id| {
                            Reading::new(SeriesId(id), Timestamp(T0 + k * S), Value::F64(k as f64))
                        })
                    })
                    .collect();
                block_on(s.emit(&rs)).unwrap();
            }
        };
        let s = block_on(Store::open(config())).unwrap();
        block_on(s.define_series(gauge("a/b/one"))).unwrap();
        block_on(s.define_series(gauge("a/b/two"))).unwrap();
        let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
        block_on(c.route(Funnel::facts(Select::All))).unwrap();
        emit(&s, 0, 10);
        while let Some(d) = c.try_next().unwrap() {
            block_on(c.confirm(d.id)).unwrap();
        }
        drop(c);
        block_on(s.shutdown()).unwrap();
        drop(s);
        let s = block_on(Store::open(config())).unwrap();
        emit(&s, 10, 36_000);
        block_on(s.shutdown()).unwrap();
        drop(s);
        let s = block_on(Store::open(config())).unwrap();
        let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
        let mut got = Vec::new();
        while let Some(d) = c.try_next().unwrap() {
            if let DeliveryKind::Fact(f) = &d.kind {
                got.push((f.position, f.series.0, f.t));
            }
            block_on(c.confirm(d.id)).unwrap();
        }
        assert_eq!(got.len(), 2 * (36_000 - 10));
        assert!(got.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!((got[0].1, got[0].2), (1, Timestamp(T0 + 10 * S)));
        block_on(s.shutdown()).unwrap();
    }

    /// Q-13249: what lies between is neither held nor known lost.
    #[test]
    fn a_resume_waits_for_the_last_position_taken_to_reach_its_end() {
        use crate::consume::{DeliveryKind, Funnel, Select, Start};
        use crate::durable::{Emitted, Writer, tests::wait};
        use crate::types::Intent;

        let mut env = Env::test(ManualClock::new(Timestamp(T0 + 100 * S)));
        env.fs = Arc::new(kvik_log::fs::MemFs::new());
        let mut config = StoreConfig::new("resume-above-head", "Etc/UTC")
            .create_if_missing(true)
            .env(env);
        config.log.min_sync_interval = std::time::Duration::ZERO;
        let w = Writer::open(&config).unwrap();
        let g = w.define(&gauge("a/b/g")).unwrap();
        let emit = |secs: i64| {
            let r = Reading::new(g, Timestamp(T0 + secs * S), Value::F64(1.0));
            if let Emitted::Queued(q) = w.emit(&[r], Intent::Normal, true).unwrap() {
                wait(q).unwrap();
            }
        };
        let drain = || {
            let mut out = Vec::new();
            while let Some(d) = w.poll_delivery("c", None).unwrap() {
                w.confirm("c", d.id).unwrap();
                out.push((matches!(d.kind, DeliveryKind::Fact(_)), d.position.sequence));
            }
            out
        };
        w.take_consumer("c", Start::Now, &Select::None).unwrap();
        w.route("c", &Funnel::facts(Select::All)).unwrap();
        for k in 0..3 {
            emit(k);
        }
        w.release("c");
        w.take_consumer("c", Start::Now, &Select::None).unwrap();
        let hub = w.hub.clone().unwrap();
        let end = hub.run_quiet(|d, _| {
            let end = d.head;
            d.void(before(end));
            end.sequence
        });
        assert_eq!(drain(), [(true, end - 2), (true, end - 1)]);
        let behind = hub.run_quiet(|d, _| d.consumers["c"].behind.unwrap());
        assert_eq!(behind.sequence, end);
        emit(3);
        assert_eq!(drain(), [(false, end), (true, end + 1)]);
        w.shutdown().unwrap();
    }

    #[test]
    fn a_condition_a_void_brings_back_into_force_is_evaluated_at_the_next_poll() {
        use crate::config::LogConfig;
        use crate::consume::{Condition, ConditionState, DeliveryKind, Funnel, Select, Start};
        use crate::durable::{Emitted, Writer, tests::wait};
        use crate::types::Intent;

        let mut env = Env::test(ManualClock::new(Timestamp(T0 + 100 * S)));
        env.fs = Arc::new(kvik_log::fs::MemFs::new());
        let log = LogConfig {
            min_sync_interval: std::time::Duration::ZERO,
            ..LogConfig::default()
        };
        let config = StoreConfig::new("void-runners", "Etc/UTC")
            .create_if_missing(true)
            .env(env)
            .log(log);
        let w = Writer::open(&config).unwrap();
        let g = w.define(&gauge("a/b/g")).unwrap();
        let emit = |secs: i64, v: f64| {
            let r = Reading::new(g, Timestamp(T0 + secs * S), Value::F64(v));
            match w.emit(&[r], Intent::Normal, true) {
                Ok(Emitted::Queued(q)) => {
                    wait(q).unwrap();
                }
                Ok(Emitted::Ready(_)) => {}
                Err(e) => panic!("{e:?}"),
            }
        };
        let drain = || {
            let mut out = Vec::new();
            while let Some(d) = w.poll_delivery("c", None).unwrap() {
                w.confirm("c", d.id).unwrap();
                out.push(d.kind);
            }
            out
        };
        w.take_consumer("c", Start::Now, &Select::None).unwrap();
        w.route("c", &Funnel::facts(Select::Ids(vec![g]))).unwrap();
        let cond = w
            .route(
                "c",
                &Funnel {
                    series: Select::Ids(vec![g]),
                    operator: None,
                    condition: Some(Condition::above(10.0)),
                },
            )
            .unwrap();
        w.unroute("c", cond).unwrap();
        emit(0, 1.0);
        drain();
        // The removal is voided: the condition is in force again, without a routing entry being taken.
        let hub = w.hub.clone().unwrap();
        hub.run_quiet(|d, _| {
            let removal = d
                .entries
                .iter()
                .rev()
                .find(|(_, e)| matches!(e, Entry::Routing(_)))
                .map(|(p, _)| *p)
                .unwrap();
            d.void(before(removal));
            assert_eq!(d.view().funnels("c").count(), 2);
        });
        emit(1, 20.0);
        let triggers: Vec<_> = drain()
            .into_iter()
            .filter_map(|k| match k {
                DeliveryKind::Trigger(t) => Some((t.funnel, t.state)),
                _ => None,
            })
            .collect();
        assert_eq!(triggers, vec![(cond, ConditionState::True)]);
        w.shutdown().unwrap();
    }
}

fn recovery_file(generation: u32) -> kvik_log::registry::RegistryFile {
    let entry = |after| {
        Entry::Recovery(kvik_log::entries::Recovery {
            after,
            stamp: None,
            boot_id: [0; 16],
            tail_bytes: 0,
            readable_commits: 0,
            mark_state: kvik_log::entries::MarkState::Readable,
            id_floor: 0,
            consumers: vec!["c".into()],
        })
    };
    kvik_log::registry::RegistryFile {
        generation,
        through: 20,
        max_series_id: 0,
        entries: vec![(5, 0, entry(4)), (12, 0, entry(9))],
    }
}

fn lost_range(first: u64, last: u64) -> kvik_log::manifest::LostRange {
    kvik_log::manifest::LostRange {
        positions: None,
        identity: (1, first),
        first: (1, first),
        last: (1, last),
        file_id: 0,
        offset: 0,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    }
}

#[test]
fn kept_resets_are_the_registry_files_recovery_entries_of_the_writers_generation_outside_lost_ranges()
 {
    let p = |s| LogPos {
        generation: 1,
        sequence: s,
    };
    let file = recovery_file(1);
    let all: Vec<_> = kept_resets(&file, 1, &[])
        .map(|(id, fa, c)| (id, fa, c.to_vec()))
        .collect();
    let c = vec!["c".to_string()];
    assert_eq!(all, vec![(p(5), p(4), c.clone()), (p(12), p(9), c.clone())]);
    assert_eq!(
        kept_resets(&file, 0, &[]).count(),
        0,
        "another generation's file"
    );
    assert_eq!(kept_resets(&recovery_file(0), 1, &[]).count(), 0);
    let held: Vec<_> = kept_resets(&file, 1, &[lost_range(10, 14)])
        .map(|(id, _, _)| id)
        .collect();
    assert_eq!(held, vec![p(5)], "an entry a recorded lost range holds");
}

/// Test reach into the deliverer for the released-prefix rigs under `durable::manifest::tests`.
impl Deliverer {
    /// Every current fact of `series` with `t ≤ to` that [`Deliverer::back`] visits, newest first, and whether the
    /// search was marked incomplete.
    pub(crate) fn back_all(
        &self,
        series: u32,
        to: i64,
    ) -> (Vec<crate::durable::index::Stored>, bool) {
        let mut out = Vec::new();
        self.back(series, to, &mut |f| {
            out.push(f.clone());
            true
        });
        (out, self.incomplete.get())
    }

    /// [`Deliverer::facts_between`] from `at` to past the head, its error as text.
    pub(crate) fn facts_from(
        &self,
        at: LogPos,
        dir: &Path,
        env: &Env,
    ) -> Result<Vec<crate::durable::index::Stored>, String> {
        let clocks = Clocks::new(env.clock.clone());
        let ctx = Ctx {
            watch: None,
            bound: None,
            fault: None,
            env,
            dir,
            clocks: &clocks,
            now: 0,
            wall: 0,
            mono: 0,
        };
        self.facts_between(at, next(self.head), &ctx)
            .map(|r| r.facts.into_iter().map(|(s, _, _)| s).collect())
            .map_err(|e| format!("{e:?}"))
    }
}
