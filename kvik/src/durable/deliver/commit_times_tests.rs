//! What a store answers with the commit times of a few batches held, against an index that lets none go (Q-13912).

use std::sync::mpsc;

use kvik_backup::fake::MemSink;
use kvik_log::entries::{Label, LabelOp};
use kvik_log::fs::Fs as _;
use kvik_log::reader::LogReader;
use kvik_log::writer::Position as LogPos;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use super::age::{Committed, unconfirmed_after};
use super::*;
use crate::StoreConfig;
use crate::consume::{Funnel, Select, Start};
use crate::durable::capped::capped;
use crate::durable::index::{KEEP_AT_OPEN, Known};
use crate::durable::manifest::listing::LISTS;
use crate::durable::manifest::tests::released_start::release_below;
use crate::durable::pause::{Gate as Pause, Point};
use crate::durable::restore::open_tests::Rig;
use crate::durable::seed::tests::world::{
    CONSUMERS, MANIFEST, Step, World, block_on, damage, log_config, next_dir, sealed_since, step,
    write_directory,
};
use crate::gate::{Gate, Input, Level};
use crate::types::SeriesId;

/// The consumer with a gate.
const GATED: &str = CONSUMERS[1];

#[derive(Clone, Debug)]
enum Op {
    World(Step),
    /// A batch that is a label change alone.
    Label,
    /// The gated consumer watches series 1.
    Watch,
    /// The newest batches of the log, this many, are damaged with a power loss: the next start takes them back.
    Torn(usize),
    /// The segments below a batch chosen are compacted and released with the store shut.
    Release(usize),
    /// The store is restored from a backup of its sealed segments: a new generation.
    Restore,
    /// A new consumer starts at the commit time of a batch chosen, or one instant to either side.
    Take(usize, i64),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        16 => step().prop_map(Op::World),
        2 => (1u64..40).prop_map(|s| Op::World(Step::Advance(s))),
        1 => Just(Op::World(Step::SyncMark)),
        2 => Just(Op::Label),
        1 => Just(Op::Watch),
        1 => (1usize..12).prop_map(Op::Torn),
        2 => any::<usize>().prop_map(Op::Release),
        2 => Just(Op::Restore),
        3 => (any::<usize>(), -1i64..=1).prop_map(|(k, d)| Op::Take(k, d)),
    ]
}

/// The sections of a history: rounds of batches, each sealed, so that one holds more batches than are kept.
fn history() -> impl Strategy<Value = Vec<Op>> {
    let round = prop::collection::vec((1u32..=3, 0u8..6, 0u64..40), 1..5).prop_map(|rs| {
        let mut ops = Vec::new();
        for (id, v, secs) in rs {
            ops.push(Op::World(Step::Advance(secs)));
            ops.push(Op::World(Step::Emit(vec![(id, 0, v, v, false)], false)));
        }
        ops.push(Op::World(Step::Seal));
        ops
    });
    let part = prop_oneof![
        1 => round,
        2 => prop::collection::vec(op(), 1..6),
    ];
    let start = [
        Op::World(Step::Route(0, 0)),
        Op::World(Step::Route(1, 2)),
        Op::Watch,
    ];
    prop::collection::vec(part, 3..8)
        .prop_map(move |parts| start.iter().cloned().chain(parts.concat()).collect())
}

/// What a history met.
#[derive(Clone, Copy, Debug, Default)]
struct Reach {
    /// Answers read from the log.
    logged: u32,
    /// A void below what was held.
    voided: u32,
    /// An answer below what is held where a loss leaves none.
    lost: u32,
    /// An answer below what is held over a released prefix.
    released: u32,
    /// An answer read across the start of a generation.
    generations: u32,
    /// Items a gate's replay would judge.
    replayed: u32,
}

impl Reach {
    fn fields(&self) -> [(&'static str, u32); 6] {
        [
            ("read from the log", self.logged),
            ("a void below the floor", self.voided),
            ("a loss", self.lost),
            ("a release", self.released),
            ("a generation change", self.generations),
            ("a gate's replay", self.replayed),
        ]
    }

    fn add(&mut self, r: Reach) {
        self.logged += r.logged;
        self.voided += r.voided;
        self.lost += r.lost;
        self.released += r.released;
        self.generations += r.generations;
        self.replayed += r.replayed;
    }
}

/// An index fed by a log reader of its own.
struct Fed {
    log: LogReader,
    index: Index,
    /// The batches it took, by last position: first position and commit time.
    batches: BTreeMap<LogPos, (LogPos, i64)>,
    /// Voids that reached below what was held.
    voided: u32,
}

impl Fed {
    fn new(w: &World, index: Index) -> Fed {
        Fed {
            log: crate::durable::start::log_reader(&w.dir, &w.env).unwrap(),
            index,
            batches: BTreeMap::new(),
            voided: 0,
        }
    }

    /// Takes the log up to `head`; whether it could.
    fn read(&mut self, head: LogPos) -> bool {
        loop {
            let Ok((u, more)) = self.log.refresh_upto(usize::MAX, head) else {
                return false;
            };
            for e in &u.events {
                match e {
                    ReadEvent::Batch(b) => {
                        self.batches.insert(b.last, (b.first, b.commit_time));
                    }
                    ReadEvent::Void { above, .. } => {
                        self.batches.retain(|p, _| p <= above);
                        let floor = self.index.floor();
                        self.voided += u32::from(floor.is_some_and(|f| f.at > *above));
                    }
                    _ => {}
                }
                self.index.apply(std::slice::from_ref(e), head);
            }
            if !more {
                return true;
            }
        }
    }
}

struct Case {
    w: World,
    keep: usize,
    /// Fed from the log as it stood at the last open.
    whole: Fed,
    /// Bounded, and fed through every crash, as a reader of another process is; beside it one that lets none go.
    follower: [Fed; 2],
    /// The batches released, by last position, with their commit times.
    gone: Vec<(LogPos, i64)>,
    /// The backups of every generation.
    sink: Arc<MemSink>,
    /// Whether this history releases rather than restores.
    releases: bool,
    damaged: bool,
    taken: usize,
    reach: Reach,
}

fn whole() -> Index {
    Index::whole()
}

fn follower(w: &World, keep: usize) -> [Fed; 2] {
    KEEP_AT_OPEN.set(Some(keep));
    let bounded = Index::without_facts();
    [Fed::new(w, bounded), Fed::new(w, whole())]
}

impl Case {
    fn new(keep: usize, releases: bool) -> Case {
        KEEP_AT_OPEN.set(Some(keep));
        LISTS.set(!releases);
        MANIFEST.set(true);
        let w = World::new();
        Case {
            whole: Fed::new(&w, whole()),
            follower: follower(&w, keep),
            w,
            keep,
            gone: Vec::new(),
            sink: Arc::new(MemSink::new()),
            releases,
            damaged: false,
            taken: 0,
            reach: Reach::default(),
        }
    }

    fn hub(&self) -> Arc<Hub> {
        self.w.store().writer().unwrap().hub.clone().unwrap()
    }

    fn op(&mut self, op: &Op) -> Result<(), TestCaseError> {
        match op {
            Op::World(s) => {
                self.w.step(s);
                if matches!(s, Step::Damage(_)) {
                    self.damaged = true;
                }
                let reopened = matches!(
                    s,
                    Step::Restart
                        | Step::Kill
                        | Step::PowerLoss
                        | Step::Directory(_)
                        | Step::Damage(_)
                        | Step::LoseCursor(_)
                );
                if reopened {
                    self.whole = Fed::new(&self.w, whole());
                }
            }
            Op::Label => label(&self.w),
            Op::Watch => {
                let c = block_on(self.w.store().consumer(GATED, Start::Now, Select::None));
                let level = Level::above(50.0).hold_up(Duration::from_secs(20));
                let gate = Gate::levels(Input::value(SeriesId(1)), [level]);
                if let Ok(c) = c {
                    let _ = block_on(c.watch("g", gate));
                }
            }
            Op::Torn(n) => self.torn(*n),
            Op::Release(k) if self.releases && self.gone.is_empty() && !self.damaged => {
                self.release(*k);
            }
            Op::Restore if !self.releases && !self.damaged => self.restore(),
            Op::Release(_) | Op::Restore => {}
            Op::Take(k, d) => return self.take(*k, *d),
        }
        Ok(())
    }

    fn torn(&mut self, n: usize) {
        self.check_head();
        self.w.power_loss();
        let mut log = crate::durable::start::log_reader(&self.w.dir, &self.w.env).unwrap();
        let events = log.refresh().unwrap().events;
        let _ = log.close();
        let batches = events.iter().rev().filter_map(|e| match e {
            ReadEvent::Batch(b) => Some(b),
            _ => None,
        });
        for b in batches.take(n) {
            let of = format!("{:016x}", b.file_id);
            let paths = self.w.fs.paths();
            let holds = |p: &&std::path::PathBuf| {
                p.starts_with(self.w.dir.join("log")) && p.to_string_lossy().contains(&of)
            };
            let segment = paths.iter().find(holds).unwrap();
            self.w.fs.poke(segment, b.offset as usize + 40, b"XXXXXXXX");
        }
        self.damaged = true;
        self.w.reopen();
        self.whole = Fed::new(&self.w, whole());
    }

    /// Seals every batch but one emitted last; the last position sealed.
    fn sealed(&mut self) -> LogPos {
        // Never refused as a duplicate, as a reading may be.
        let emit = |w: &mut World| {
            label(w);
            if let Some(before) = w.sealing.take() {
                sealed_since(w.store(), &before);
            }
        };
        // A segment's age counts from this process's first batch in it; and a seal may be due already, after which a
        // batch may lie in the next segment.
        emit(&mut self.w);
        self.w.step(&Step::SyncMark);
        let last = self.check_head();
        self.w.step(&Step::Seal);
        emit(&mut self.w);
        self.check_head();
        last
    }

    fn release(&mut self, k: usize) {
        self.sealed();
        self.w.shut();
        let ends: Vec<LogPos> = self.whole.batches.keys().copied().collect();
        // One that covers the release, and the kept log holds a batch.
        write_directory(&self.w.env, &self.w.dir, usize::MAX);
        let below = ends[k % (ends.len() - 1)];
        let mut config = StoreConfig::new(&self.w.dir, "Etc/UTC")
            .log(log_config())
            .env(self.w.env.clone());
        config.compaction.enabled = false;
        config.chunk_job = true;
        if let Some(last) = release_below((&self.w.fs, &self.w.clock), &config, below) {
            let gone = self.whole.batches.range(..=last);
            self.gone = gone.map(|(p, (_, t))| (*p, *t)).collect();
        }
        self.w.reopen();
        self.whole = Fed::new(&self.w, whole());
        self.follower = follower(&self.w, self.keep);
    }

    fn restore(&mut self) {
        let last = self.sealed();
        let rig = Rig {
            fs: self.w.fs.clone(),
            clock: self.w.clock.clone(),
            envs: Default::default(),
            boot: crate::env::FixedBootId::new(Some([self.w.boot; 16])),
        };
        let from = self.w.dir.to_str().unwrap();
        rig.listed(self.w.store(), from, last);
        if let Some(s) = self.w.store.take() {
            block_on(s.shutdown()).unwrap();
        }
        rig.upload(from, &self.sink);
        let dir = next_dir();
        rig.restore(dir.to_str().unwrap(), self.sink.clone())
            .unwrap();
        self.w.dir = dir;
        self.w.reopen();
        self.whole = Fed::new(&self.w, whole());
        self.follower = follower(&self.w, self.keep);
    }

    /// Takes in what the deliverer has; whether the whole index is there too.
    fn check_head(&mut self) -> LogPos {
        let head = self.hub().run_quiet(|d, c| {
            d.pump(c);
            d.head
        });
        assert!(self.whole.read(head), "the log cannot be read");
        head
    }

    fn check(&mut self, picks: &[usize]) -> Result<(), TestCaseError> {
        let head = self.check_head();
        for name in CONSUMERS {
            self.age(name)?;
        }
        self.replay()?;
        let voided = self.follower[0].voided;
        if self.follower.iter_mut().all(|f| f.read(head)) {
            self.reach.voided += self.follower[0].voided - voided;
        } else {
            self.follower = follower(&self.w, self.keep);
            self.follower.iter_mut().for_each(|f| assert!(f.read(head)));
        }
        let ends: Vec<(LogPos, (LogPos, i64))> =
            self.whole.batches.iter().map(|(p, b)| (*p, *b)).collect();
        for k in picks {
            let Some((last, (first, t))) = ends.get(k % ends.len().max(1)).copied() else {
                break;
            };
            for p in [before_first(first), first, last] {
                self.after(p)?;
            }
            for at in [t - 1, t, t + 1] {
                self.at(at, None)?;
                self.at(at, Some(0))?;
            }
        }
        Ok(())
    }

    /// The age of `name` is that of the batch the whole index names.
    fn age(&mut self, name: &str) -> Result<(), TestCaseError> {
        let hub = self.hub();
        let of = hub.run_quiet(|d, _| {
            d.consumers
                .get(name)
                .map(|rt| (d.age_of(rt), unconfirmed_after(rt)))
        });
        let Some((of, from)) = of else {
            return Ok(());
        };
        let want = match of {
            Committed::Taken { .. } => return Ok(()),
            Committed::Unknown if from.is_none() => None,
            _ => {
                let from = from.expect("a batch to look for");
                self.whole.index.commit_time_after(from).told()
            }
        };
        let now = self.w.clock.wall().0;
        let want = want.map(|t| Duration::from_nanos((now - t).max(0) as u64));
        let got = self.w.store().consumer_stats(name).unwrap().cursor_age;
        prop_assert_eq!(got, want, "{} {:?}", name, of);
        Ok(())
    }

    /// The instants of a gate's replay are the commit times of its items' batches.
    fn replay(&mut self) -> Result<(), TestCaseError> {
        let items = self.hub().run_quiet(|d, c| {
            let known = d.consumers.contains_key(GATED);
            known.then(|| d.replay_times(GATED, c)).flatten()
        });
        for (p, t) in items.into_iter().flatten() {
            let batch = self.whole.batches.range(p..).next();
            prop_assert_eq!(batch.map(|(_, (_, t))| *t), Some(t), "at {:?}", p);
            self.reach.replayed += 1;
        }
        Ok(())
    }

    /// Runs `f` on the deliverer, with the follower's index for its own if `follows`.
    fn on<R>(&mut self, follows: bool, f: impl FnOnce(&mut Deliverer) -> R) -> R {
        let index = &mut self.follower[0].index;
        self.w
            .store()
            .writer()
            .unwrap()
            .hub
            .as_ref()
            .unwrap()
            .run_quiet(|d, _| {
                if follows {
                    std::mem::swap(&mut d.index, index);
                }
                let r = f(d);
                if follows {
                    std::mem::swap(&mut d.index, index);
                }
                r
            })
    }

    /// The first batch above `p`: by the deliverer's index and by the follower's.
    fn after(&mut self, p: LogPos) -> Result<(), TestCaseError> {
        for follows in [false, true] {
            let (got, want) = match self.on(follows, |d| d.index.commit_time_after(p)) {
                Known::Held(t) => {
                    let of = if follows {
                        &self.follower[1]
                    } else {
                        &self.whole
                    };
                    (t, of.index.commit_time_after(p).told())
                }
                Known::Below(f) => {
                    let t = self.hub().read_commit_time(p, f.at).unwrap();
                    self.reach.logged += 1;
                    self.reach.lost += u32::from(self.damaged && t.is_none());
                    self.reach.released += u32::from(!self.gone.is_empty());
                    let next = self.whole.batches.range(next(p)..).next();
                    let ahead = next.is_some_and(|(q, _)| q.generation > p.generation);
                    if self.damaged && ahead && t.is_none() {
                        // The last batch of `p`'s generation may be the one lost (Q-13914).
                        continue;
                    }
                    self.reach.generations += u32::from(ahead);
                    (t, self.whole.index.commit_time_after(p).told())
                }
            };
            prop_assert_eq!(got, want, "after {:?}, follower {}", p, follows);
        }
        Ok(())
    }

    fn position_at(&self, at: i64) -> LogPos {
        let released = || self.gone.iter().rev().find(|(_, t)| *t <= at).map(|b| b.0);
        let kept = self.whole.index.commit_at(at).told();
        kept.or_else(released).unwrap_or_default()
    }

    /// `p`, or the end of the last batch kept at or below it: a sealed segment tells its last commit time where that
    /// batch is lost, and a start after the loss is one before it.
    fn kept(&self, p: LogPos) -> LogPos {
        if !self.damaged {
            return p;
        }
        let gone = self.gone.iter().map(|(q, _)| q);
        let ends = self.whole.batches.keys().chain(gone);
        ends.filter(|q| **q <= p).max().copied().unwrap_or_default()
    }

    /// Waits for the loss of a hole that a read met: a thread of the store records it. With an older loss known, that
    /// of this hole may still be missing, so the read is made again until `end`.
    fn found(&self, end: std::time::Instant) {
        loop {
            std::thread::sleep(Duration::from_millis(1));
            let losses = self.w.store().losses();
            assert!(std::time::Instant::now() < end, "{losses:?}");
            if !losses.is_empty() {
                return;
            }
        }
    }

    /// The last position committed at or before `at`, as a start at the time after it takes it.
    fn at(&mut self, at: i64, follows: Option<u8>) -> Result<(), TestCaseError> {
        let follows = follows.is_some();
        let start = Start::Time(crate::Timestamp(at + 1));
        let job = self.on(follows, |d| d.start_job("nobody", start, None));
        let mut read = job.as_ref().map(|j| self.hub().read_start(j));
        let end = std::time::Instant::now() + Duration::from_secs(60);
        while self.damaged && matches!(read, Some(Err(crate::backend::Error::NotAvailable(_)))) {
            // Until the store has found the damage, no start is taken where it may hide the batch.
            self.found(end);
            read = job.as_ref().map(|j| self.hub().read_start(j));
        }
        let read = read.map(Result::unwrap);
        let below = matches!(self.on(follows, |d| d.index.commit_at(at)), Known::Below(_));
        prop_assert!(!below || job.is_some());
        let got = self.on(follows, |d| {
            assert!(d.start_job("nobody", start, read.as_ref()).is_none());
            d.position_before(crate::Timestamp(at + 1), read.as_ref())
        });
        self.reach.logged += u32::from(below);
        let got = got.unwrap();
        let (got, want) = if follows && job.is_none() {
            let held = self.follower[1].index.commit_at(at).told();
            (got, held.unwrap())
        } else {
            (self.kept(got), self.position_at(at))
        };
        prop_assert_eq!(got, want, "at {}, follower {}", at, follows);
        Ok(())
    }

    fn take(&mut self, k: usize, d: i64) -> Result<(), TestCaseError> {
        self.check_head();
        let n = self.whole.batches.len().max(1);
        let Some((_, t)) = self.whole.batches.values().nth(k % n).copied() else {
            return Ok(());
        };
        let name = format!("t{}", self.taken);
        self.taken += 1;
        let want = self.position_at(t + d - 1);
        let start = Start::Time(crate::Timestamp(t + d));
        let take = || block_on(self.w.store().consumer(&name, start, Select::None));
        let mut c = take();
        let end = std::time::Instant::now() + Duration::from_secs(60);
        while self.damaged && matches!(c, Err(crate::ConsumerError::NotAvailable { .. })) {
            self.found(end);
            c = take();
        }
        let c = c.unwrap();
        let cursor = self.w.store().consumer_stats(&name).unwrap().cursor;
        drop(c);
        let cursor = LogPos {
            generation: cursor.generation,
            sequence: cursor.sequence,
        };
        prop_assert_eq!(self.kept(cursor), want);
        Ok(())
    }
}

fn label(w: &World) {
    let label = Entry::Label(Label {
        id: 1,
        from: None,
        items: vec![("k".into(), LabelOp::Set("v".into()))],
    });
    w.store().writer().unwrap().commit_given(label).unwrap();
}

fn before_first(p: LogPos) -> LogPos {
    LogPos {
        sequence: p.sequence.saturating_sub(1),
        ..p
    }
}

#[test]
fn a_bounded_index_answers_as_the_whole_one() {
    // Half a second a case.
    let mut runner = capped(2_048);
    let cases = runner.config().cases;
    let reach = std::cell::Cell::new(Reach::default());
    let picks = prop::collection::vec(any::<usize>(), 2);
    let step = (history(), 1usize..=8, any::<bool>(), picks);
    let run = runner.run(&step, |(ops, keep, releases, picks)| {
        let mut c = Case::new(keep, releases);
        for (i, op) in ops.iter().enumerate() {
            c.op(op)?;
            let picks: Vec<usize> = picks.iter().map(|k| k.wrapping_add(i)).collect();
            c.check(&picks)?;
        }
        c.check(&(0..c.whole.batches.len()).collect::<Vec<_>>())?;
        c.w.shut();
        let mut r = reach.get();
        r.add(c.reach);
        reach.set(r);
        Ok(())
    });
    KEEP_AT_OPEN.set(None);
    LISTS.set(true);
    MANIFEST.set(false);
    run.unwrap();
    let reach = reach.get();
    println!("{cases} histories: {reach:?}");
    if cases >= 1_024 {
        for (what, n) in reach.fields() {
            assert!(n > 0, "no history met {what}");
        }
    }
}

/// Readings of one series, one batch each, a second apart; the time of each.
fn emits(w: &mut World, n: usize) -> Vec<i64> {
    let one = |w: &mut World| {
        w.step(&Step::Advance(1));
        w.step(&Step::Emit(vec![(1, 0, 1, 0, false)], false));
        w.clock.wall().0
    };
    (0..n).map(|_| one(w)).collect()
}

/// A world whose indexes keep the newest `n` batches.
fn keeping(n: usize) -> World {
    KEEP_AT_OPEN.set(Some(n));
    let w = World::new();
    KEEP_AT_OPEN.set(None);
    w
}

fn slow_path(w: &World) -> u64 {
    w.store().stats().delivery.slow_path
}

fn hub_of(w: &World) -> Arc<Hub> {
    w.store().writer().unwrap().hub.clone().unwrap()
}

fn cursor(w: &World, name: &str) -> crate::types::Position {
    w.store().consumer_stats(name).unwrap().cursor
}

#[test]
fn a_take_from_an_old_time_lets_live_delivery_run_while_it_reads() {
    let mut w = keeping(2);
    let live = block_on(w.store().consumer("live", Start::Now, Select::None)).unwrap();
    block_on(live.route(Funnel::facts(Select::All))).unwrap();
    let mut live = live;
    let times = emits(&mut w, 8);
    let mut ends = Vec::new();
    while let Some(d) = live.try_next().unwrap() {
        block_on(live.confirm(d.id)).unwrap();
        ends.push(d.position);
    }
    let ends = ends[ends.len() - 8..].to_vec();
    let before = slow_path(&w);
    let reading = Pause::new(&w.dir, Point::StartRead);
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|t| {
        let start = Start::Time(crate::Timestamp(times[3]));
        let store = w.store();
        let taker = t.spawn(move || block_on(store.consumer("old", start, Select::None)).unwrap());
        reading.reached();
        let clock = w.clock.clone();
        t.spawn(move || {
            clock.advance(Duration::from_secs(1));
            let r = crate::Reading::new(SeriesId(1), clock.wall(), crate::Value::F64(3.0));
            block_on(store.emit(&[r])).unwrap();
            let got = live.try_next().unwrap();
            tx.send(got.map(|d| d.position)).unwrap();
        });
        let got = rx.recv_timeout(Duration::from_secs(10));
        reading.release();
        drop(taker.join().unwrap());
        assert!(got.expect("the delivery waited for the read") > ends.last().copied());
        assert_eq!(store.stats().delivery.slow_path, before + 1);
        assert_eq!(store.consumer_stats("old").unwrap().cursor, ends[2]);
    });
    w.shut();
}

/// What was read may lie in batches a void took back since.
#[test]
fn a_void_while_a_start_is_read_for_makes_the_take_read_again() {
    let mut w = keeping(2);
    let times = emits(&mut w, 8);
    let before = slow_path(&w);
    let reading = Pause::new(&w.dir, Point::StartRead);
    let start = Start::Time(crate::Timestamp(times[3]));
    std::thread::scope(|t| {
        let store = w.store();
        let taker = t.spawn(move || block_on(store.consumer("old", start, Select::None)).unwrap());
        reading.reached();
        hub_of(&w).run_quiet(|d, _| d.voids += 1);
        reading.release();
        taker.join().unwrap();
    });
    assert_eq!(slow_path(&w), before + 2);
    // Known now and not dormant: where it starts is settled.
    drop(block_on(w.store().consumer("old", start, Select::None)).unwrap());
    assert_eq!(slow_path(&w), before + 2);
    // Held, so no read.
    let start = Start::Time(crate::Timestamp(times[7]));
    drop(block_on(w.store().consumer("new", start, Select::None)).unwrap());
    assert_eq!(slow_path(&w), before + 2);
    w.shut();
}

#[test]
fn polls_and_confirmations_of_a_consumer_far_behind_read_no_log_for_its_age() {
    let mut w = keeping(2);
    let mut c = block_on(w.store().consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::All))).unwrap();
    let times = emits(&mut w, 40);
    let before = slow_path(&w);
    let mut done = 0;
    let mut confirm = |c: &mut crate::Consumer, n: usize| {
        while done < n {
            let d = c.try_next().unwrap().expect("one for each batch");
            done += usize::from(matches!(d.kind, crate::consume::DeliveryKind::Fact(_)));
            block_on(c.confirm(d.id)).unwrap();
        }
    };
    let age = || w.store().consumer_stats("c").unwrap().cursor_age;
    let since = |t: i64| Some(Duration::from_nanos((w.clock.wall().0 - t) as u64));
    confirm(&mut c, 10);
    assert_eq!(slow_path(&w), before);
    // The question reads, once for each cursor.
    for _ in 0..3 {
        assert_eq!(age(), since(times[10]));
        assert_eq!(slow_path(&w), before + 1);
    }
    confirm(&mut c, 20);
    assert_eq!(slow_path(&w), before + 1);
    assert_eq!(age(), since(times[20]));
    assert_eq!(slow_path(&w), before + 2);
    confirm(&mut c, 39);
    assert_eq!(age(), since(times[39]));
    assert_eq!(slow_path(&w), before + 2, "among those held");
    drop(c);
    w.shut();
}

/// Q-13910: what is held still answers; below it the log as it stands does, for a start once the loss is found.
#[test]
fn a_batch_lost_after_it_was_taken_has_a_commit_time_only_while_it_is_held() {
    for (keep, held) in [(100, true), (2, false)] {
        let mut w = keeping(keep);
        let times = emits(&mut w, 8);
        let mut whole = Fed::new(&w, Index::whole());
        whole.read(hub_of(&w).run_quiet(|d, c| {
            d.pump(c);
            d.head
        }));
        let ends: Vec<LogPos> = whole.batches.keys().rev().take(8).rev().copied().collect();
        assert_eq!(damage(&w.fs, &w.env, &w.dir, 3), [1]);
        let hub = hub_of(&w);
        let after = |p| match hub.run_quiet(|d, _| d.index.commit_time_after(p)) {
            Known::Held(t) => t,
            Known::Below(f) => hub.read_commit_time(p, f.at).unwrap(),
        };
        assert_eq!(after(ends[2]), held.then_some(times[3]));
        assert_eq!(after(ends[4]), Some(times[5]));
        let start = Start::Time(crate::Timestamp(times[3] + 1));
        let take = |w: &World| block_on(w.store().consumer("old", start, Select::None)).map(drop);
        if !held {
            match take(&w) {
                Err(crate::ConsumerError::NotAvailable { .. }) => {}
                // The store's own watch came first.
                Ok(()) => assert_ne!(w.store().losses().len(), 0),
                Err(e) => panic!("{e:?}"),
            }
            KEEP_AT_OPEN.set(Some(keep));
            w.step(&Step::Restart);
            KEEP_AT_OPEN.set(None);
            assert!(w.store().losses().iter().any(|l| l.recorded));
        }
        take(&w).unwrap();
        let want = ends[if held { 3 } else { 2 }];
        assert_eq!(cursor(&w, "old"), crate::durable::index::pos(want));
        w.shut();
    }
}

/// The segment of each batch that ends at one of `ends`: a slow run may have cut one more, or not sealed the last.
fn segments_of(w: &World, ends: &[LogPos]) -> Vec<std::path::PathBuf> {
    let mut log = crate::durable::start::log_reader(&w.dir, &w.env).unwrap();
    let events = log.refresh().unwrap().events;
    log.close().unwrap();
    let segment = |file_id: u64| {
        let of = format!("{file_id:016x}.");
        let mut paths = w.fs.paths().into_iter();
        let log = w.dir.join(kvik_log::store::LOG_DIR);
        let named =
            |p: &std::path::PathBuf| p.starts_with(&log) && p.to_string_lossy().contains(&of);
        paths.find(named).unwrap()
    };
    let batches = events.iter().filter_map(|e| match e {
        ReadEvent::Batch(b) if ends.contains(&b.last) => Some(segment(b.file_id)),
        _ => None,
    });
    batches.collect()
}

/// The start `t` asks for with two batches held, once `lose` has taken segments of eight batches, each sealed.
fn start_over(
    at: usize,
    lose: impl Fn(&World, &[std::path::PathBuf]),
) -> (Result<LogPos, crate::error::ConsumerError>, Vec<LogPos>) {
    let mut w = keeping(2);
    let mut times = Vec::new();
    for _ in 0..8 {
        times.extend(emits(&mut w, 1));
        w.step(&Step::Seal);
    }
    let mut whole = Fed::new(&w, Index::whole());
    whole.read(hub_of(&w).run_quiet(|d, c| {
        d.pump(c);
        d.head
    }));
    let end_of = |t: i64| {
        let mut of = whole.batches.iter().filter(|b| b.1.1 <= t);
        *of.next_back().unwrap().0
    };
    let ends: Vec<LogPos> = times.iter().map(|t| end_of(*t)).collect();
    lose(&w, &segments_of(&w, &ends));
    let start = Start::Time(crate::Timestamp(times[at] + 1));
    let got = block_on(w.store().consumer("old", start, Select::None)).map(drop);
    let got = got.map(|()| w.store().consumer_stats("old").unwrap().cursor);
    let got = got.map(|p| {
        *whole
            .batches
            .keys()
            .find(|e| crate::durable::index::pos(**e) == p)
            .unwrap()
    });
    w.shut();
    (got, ends)
}

/// Its batches may have been committed by the time, and be back.
#[test]
fn a_start_whose_batch_may_lie_in_a_segment_gone_or_damaged_with_no_record_is_not_available() {
    let gone =
        |k: usize| move |w: &World, of: &[std::path::PathBuf]| w.fs.remove_file(&of[k]).unwrap();
    let hurt = |k: usize| {
        move |w: &World, of: &[std::path::PathBuf]| {
            // The trailer too, which tells the commit times of a segment whose batches do not read.
            let from = kvik_log::header::HEADER_LEN;
            let len = w.fs.read(&of[k]).unwrap().len();
            w.fs.poke(&of[k], from, &vec![b'X'; len - from])
        }
    };
    let (all, ends) = start_over(4, |_, _| ());
    assert_eq!(all.unwrap(), ends[4]);
    // Batch 4 is the time's. The last two are above what is read back while the index holds their commit times, which a
    // read on the way may take from it.
    let answers = |got: Vec<Result<LogPos, crate::error::ConsumerError>>| {
        let seen: Vec<_> = got.iter().take(6).map(|g| g.is_ok()).collect();
        assert_eq!(seen, [true, true, true, true, false, false], "{got:?}");
        assert!(got.iter().flatten().all(|p| *p == ends[4]), "{got:?}");
        for e in got.into_iter().filter_map(Result::err) {
            assert!(format!("{e:?}").starts_with("NotAvailable"), "{e:?}");
        }
    };
    answers((0..7).map(|k| start_over(4, gone(k)).0).collect());
    answers((0..7).map(|k| start_over(4, hurt(k)).0).collect());
}

/// A void may leave the floor where a generation ends: the first batch of the next follows it, and the log says so.
#[test]
fn the_log_tells_the_batch_after_a_floor_where_a_generation_ends() {
    let mut c = Case::new(1_000, false);
    c.restore();
    label(&c.w);
    let head = c.check_head();
    let ends = c.whole.batches.keys();
    let old = ends.filter(|p| p.generation < head.generation).max();
    let old = *old.expect("a batch of the generation before");
    let want = c.whole.index.commit_time_after(old).told();
    assert!(want.is_some());
    assert_eq!(c.hub().read_commit_time(old, old).unwrap(), want);
    c.w.shut();
    KEEP_AT_OPEN.set(None);
    LISTS.set(true);
    MANIFEST.set(false);
}

/// The position a batch of one reading ends at, committed `secs` from now.
fn emit_in(store: &crate::Store, w: (&crate::env::ManualClock, &Hub), secs: u64) -> LogPos {
    let (clock, hub) = w;
    clock.advance(Duration::from_secs(secs));
    let r = crate::Reading::new(SeriesId(1), clock.wall(), crate::Value::F64(1.0));
    block_on(store.emit(&[r])).unwrap();
    hub.run_quiet(|d, c| {
        d.pump(c);
        d.head
    })
}

/// A start ahead of the clock: a batch committed before it during the read answers, though it is no longer held.
#[test]
fn a_batch_taken_and_let_go_while_a_start_is_read_for_makes_the_take_read_again() {
    let mut w = keeping(1);
    emits(&mut w, 3);
    KEEP_AT_OPEN.set(Some(1));
    w.step(&Step::Directory(usize::MAX));
    KEEP_AT_OPEN.set(None);
    assert!(w.store().stats().ingest.start_seeded);
    let before = slow_path(&w);
    let start = Start::Time(crate::Timestamp(w.clock.wall().0 + 5_000_000_000));
    let reading = Pause::new(&w.dir, Point::StartRead);
    let hub = hub_of(&w);
    let want = std::thread::scope(|t| {
        let store = w.store();
        let taker = t.spawn(move || block_on(store.consumer("c", start, Select::None)).unwrap());
        reading.reached();
        let want = emit_in(store, (&w.clock, &hub), 1);
        for _ in 0..3 {
            emit_in(store, (&w.clock, &hub), 10);
        }
        let held = hub.run_quiet(|d, _| d.index.floor()).unwrap();
        assert!(held.at > want, "{held:?}");
        reading.release();
        drop(taker.join().unwrap());
        want
    });
    assert_eq!(slow_path(&w), before + 2);
    assert_eq!(cursor(&w, "c"), crate::durable::index::pos(want));
    w.shut();
}

#[test]
fn a_consumer_being_taken_is_in_use_while_its_start_is_read_for_again() {
    let mut w = keeping(2);
    let times = emits(&mut w, 8);
    let start = Start::Time(crate::Timestamp(times[3]));
    let committed = Pause::new(&w.dir, Point::TakeCommitted);
    std::thread::scope(|t| {
        let store = w.store();
        let emits = Select::Ids(vec![SeriesId(3)]);
        let taker = t.spawn(move || block_on(store.consumer("old", start, emits)).unwrap());
        committed.reached();
        hub_of(&w).run_quiet(|d, _| d.voids += 1);
        let reading = Pause::new(&w.dir, Point::StartRead);
        committed.release();
        reading.reached();
        let again = block_on(store.consumer("old", start, Select::None)).map(drop);
        assert!(
            matches!(again, Err(crate::error::ConsumerError::InUse(_))),
            "{again:?}"
        );
        reading.release();
        taker.join().unwrap();
    });
    w.shut();
}

#[test]
fn an_age_the_log_could_not_be_read_for_is_read_for_again() {
    let mut w = keeping(2);
    let mut c = block_on(w.store().consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::All))).unwrap();
    let times = emits(&mut w, 8);
    assert!(c.try_next().unwrap().is_some());
    let age = || w.store().consumer_stats("c").unwrap().cursor_age;
    w.fs.fail_reads(Some("log/"));
    assert_eq!(age(), None);
    w.fs.fail_reads(None);
    let since = w.clock.wall().0 - times[0];
    assert_eq!(age(), Some(Duration::from_nanos(since as u64)));
    drop(c);
    w.shut();
}
