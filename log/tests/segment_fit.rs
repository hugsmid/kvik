//! Segment fit (`format.md` A.4 Creation, Q-3523, Q-3600): segments created ahead at the length the load needs,
//! a batch too long for a short one, crashes and faults on that path, and reopening and reading a log of mixed
//! segment lengths.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_log::batch::SegmentIdentity;
use kvik_log::content::{BatchContent, Item};
use kvik_log::entries::Entry;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::{FaultOp as MemOp, MemFs, MemOp as OpRecord};
use kvik_log::header::FileHeader;
use kvik_log::name::SegmentName;
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig};
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::fit::SEGMENT_FLOOR;
use kvik_log::writer::{
    Ack, Call, CallSource, Clock, CommitError, IngestQueue, LogWriter, Wait, WriterConfig,
    create_segment, seal_segment_described,
};
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

const STORE_ID: [u8; 16] = [7; 16];
const BOOT: [u8; 16] = [9; 16];
const NEXT_BOOT: [u8; 16] = [10; 16];
const T0: i64 = 1_767_225_600_000_000_000;
const MIB: u64 = 1 << 20;
const SEG: u64 = 16 * MIB;
const SEAL: Duration = Duration::from_secs(300);

fn dir() -> PathBuf {
    PathBuf::from("store")
}

fn cfg() -> WriterConfig {
    WriterConfig {
        segment_size: SEG,
        seal_interval: SEAL,
        min_sync_interval: Duration::ZERO,
        max_batch_bytes: 8 * MIB,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        ..WriterConfig::default()
    }
}

/// `rows` facts with 255 bytes of text each that no encoding shortens much: about 300 bytes a row in the log.
fn rows(seed: u64, rows: usize) -> Vec<Item> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..rows)
        .map(|i| {
            let text: String = (0..255)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    char::from(b'a' + (x % 26) as u8)
                })
                .collect();
            Item::Fact(FactRow {
                series_id: 1,
                t: T0 + i as i64,
                quality: Quality::Good,
                flags: FactFlags::default(),
                value: Value::Text(text),
                changed_at: None,
            })
        })
        .collect()
}

#[derive(Debug, Default)]
struct TestClock(Mutex<Duration>);

impl Clock for TestClock {
    fn monotonic(&self) -> Duration {
        *self.0.lock().unwrap()
    }
    fn wall(&self) -> i64 {
        T0 + self.monotonic().as_nanos() as i64
    }
}

struct H {
    fs: MemFs,
    cfg: WriterConfig,
    w: LogWriter,
    q: IngestQueue,
    now: Duration,
    calls: BTreeMap<u64, Vec<Item>>,
    done: BTreeMap<u64, Result<Ack, CommitError>>,
    /// Every creation's requested length, in order.
    created: Vec<u64>,
    /// Creations that replaced a short spare.
    replaced: u64,
}

impl H {
    fn new(cfg: WriterConfig) -> Self {
        Self::open(MemFs::new(), cfg, Duration::ZERO)
    }

    fn open(fs: MemFs, cfg: WriterConfig, now: Duration) -> Self {
        Self::open_on(BOOT, fs, cfg, now)
    }

    fn open_on(boot: [u8; 16], fs: MemFs, cfg: WriterConfig, now: Duration) -> Self {
        let store = StoreDir::open(Arc::new(fs.clone()), &dir(), Some(&new_store())).unwrap();
        let w = LogWriter::open(
            store,
            cfg.clone(),
            Some(boot),
            now,
            T0 + now.as_nanos() as i64,
        )
        .unwrap();
        let mut h = Self {
            fs,
            q: IngestQueue::new(cfg.ingest_queue, u64::MAX),
            cfg,
            w,
            now,
            calls: BTreeMap::new(),
            done: BTreeMap::new(),
            created: Vec::new(),
            replaced: 0,
        };
        h.maint();
        h
    }

    fn wall(&self) -> i64 {
        T0 + self.now.as_nanos() as i64
    }

    fn submit(&mut self, items: Vec<Item>) -> u64 {
        let call = Call::new(items.clone(), self.cfg.call_limit()).unwrap();
        let id = self.q.push(call).unwrap();
        self.calls.insert(id, items);
        id
    }

    fn maint(&mut self) {
        for _ in 0..2 {
            if let Some(req) = self.w.segment_request(self.wall()) {
                self.created.push(req.len);
                self.replaced += u64::from(req.discard.is_some());
                let r = create_segment(&self.fs, &req, &self.w.halt());
                if let Ok(a) = &r {
                    let len = self.fs.read(&req.path()).unwrap().len() as u64;
                    assert_eq!(
                        len,
                        req.len,
                        "segment {} created at its length",
                        a.id().file_id
                    );
                }
                self.w.segment_created(r);
            }
            for job in self.w.take_seal_jobs(self.now) {
                let r = seal_segment_described(&self.fs, &job, &self.w.halt());
                self.w.seal_done(job, r, self.now);
            }
        }
    }

    fn step(&mut self) {
        let s = self.w.step(self.now, self.wall(), &mut self.q);
        for (id, r) in s.done {
            assert!(
                self.done.insert(id, r).is_none(),
                "call {id} finished twice"
            );
        }
        self.maint();
    }

    /// Steps until the queue is empty or the store is read-only, a millisecond apart.
    fn drain(&mut self) {
        for _ in 0..1_000 {
            self.step();
            if self.q.is_empty() || self.w.fault().is_some() || self.fs.crashed() {
                return;
            }
            self.now += Duration::from_millis(1);
        }
        panic!("the queue does not drain");
    }

    /// Commits `items` as one call and waits for it.
    fn commit(&mut self, items: Vec<Item>) -> u64 {
        let id = self.submit(items);
        self.drain();
        id
    }

    /// Moves to the next timed seal and takes it.
    fn seal_by_time(&mut self) {
        self.now += SEAL;
        self.step();
    }

    fn acked(&self) -> usize {
        self.done.values().take_while(|r| r.is_ok()).count()
    }
}

fn seg_name(file_id: u64) -> String {
    SegmentName {
        generation: 0,
        file_id,
        sealed: false,
    }
    .to_string()
}

fn new_store() -> NewStore {
    NewStore {
        store_id: STORE_ID,
        created_at: T0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "kvik test".into(),
    }
}

/// `.open` and `.kvl` files under `log/` by file id: name and current length.
fn segment_files(fs: &MemFs) -> BTreeMap<u64, (SegmentName, u64)> {
    let log = dir().join("log");
    fs.paths()
        .into_iter()
        .filter(|p| p.parent() == Some(log.as_path()))
        .filter_map(|p| {
            let name = SegmentName::parse(p.file_name()?.to_str()?)?;
            Some((name.file_id, (name, fs.read(&p)?.len() as u64)))
        })
        .collect()
}

/// Every complete batch in the segments' current bytes, in file order.
fn stored_items(fs: &MemFs) -> Vec<Item> {
    let mut out = Vec::new();
    for (id, (name, _)) in segment_files(fs) {
        let bytes = fs.read(&dir().join("log").join(name.to_string())).unwrap();
        let ident = SegmentIdentity {
            store_id: STORE_ID,
            file_id: id,
            generation: name.generation,
        };
        for b in &scan(&bytes, &ident, ScanLimit::End).unwrap().batches {
            out.extend(BatchContent::decode(b).unwrap().items);
        }
    }
    out
}

/// Bytes written to each `.open` file before its first sync: the zero-fill of its creation.
fn zero_filled(ops: &[OpRecord]) -> u64 {
    let mut synced = BTreeSet::new();
    let mut total = 0;
    for o in ops.iter().filter(|o| o.ok) {
        let open = o.path.extension().is_some_and(|e| e == "open");
        match o.op {
            MemOp::Write if open && !synced.contains(&o.path) => total += o.len,
            MemOp::Sync if open => {
                synced.insert(o.path.clone());
            }
            _ => {}
        }
    }
    total
}

fn acked_items(h: &H) -> Vec<Item> {
    h.calls
        .values()
        .take(h.acked())
        .flatten()
        .cloned()
        .collect()
}

fn assert_prefix_stored(fs: &MemFs, want: &[Item]) {
    let got = stored_items(fs);
    assert!(
        got.len() >= want.len(),
        "{} of {} acknowledged entries stored",
        got.len(),
        want.len()
    );
    assert!(
        got[..want.len()] == want[..],
        "the acknowledged entries are the log's first"
    );
}

#[test]
fn the_first_creation_after_a_start_is_segment_size() {
    let h = H::new(cfg());
    assert_eq!(h.created, vec![SEG]);
}

#[test]
fn a_quiet_seal_interval_creates_the_next_segment_at_the_floor() {
    let mut h = H::new(cfg());
    h.commit(rows(1, 10));
    h.seal_by_time();
    assert_eq!(h.created, vec![SEG, SEG, SEGMENT_FLOOR]);
    let files = segment_files(&h.fs);
    assert_eq!(files[&3].1, SEGMENT_FLOOR);
    assert!(files[&1].0.sealed);
}

#[test]
fn a_busy_seal_interval_creates_four_times_its_bytes_rounded_to_4096() {
    let mut h = H::new(cfg());
    for i in 0..4 {
        h.commit(rows(i, 2_000));
    }
    h.seal_by_time();
    let bytes = segment_files(&h.fs)[&1].1;
    let len = *h.created.last().unwrap();
    assert!(len > SEGMENT_FLOOR && len.is_multiple_of(4096));
    assert!(
        len >= 4 * (bytes - 200) && len < 4 * bytes + 4096,
        "{len} for {bytes}"
    );
}

#[test]
fn a_full_roll_within_the_seal_interval_creates_segment_size() {
    let mut h = H::new(WriterConfig {
        segment_size: 8 * MIB,
        ..cfg()
    });
    h.commit(rows(1, 10));
    h.seal_by_time();
    assert_eq!(h.created, vec![8 * MIB, 8 * MIB, SEGMENT_FLOOR]);
    // Segment 2 fills within a second and rolls to segment 3: the rate asks for more than `segment_size`.
    for i in 0..12 {
        h.commit(rows(10 + i, 3_000));
    }
    assert_eq!(h.created[3..].first(), Some(&(8 * MIB)));
}

#[test]
fn a_floor_segment_filled_in_thirty_seconds_creates_the_next_at_segment_size() {
    let mut h = H::new(WriterConfig {
        segment_size: 64 * MIB,
        ..cfg()
    });
    h.commit(rows(1, 10));
    h.seal_by_time();
    h.commit(rows(2, 10));
    h.seal_by_time();
    assert_eq!(*h.created.last().unwrap(), SEGMENT_FLOOR);
    let before = h.created.len();
    h.now += Duration::from_secs(30);
    for i in 0..40 {
        if h.created.len() > before {
            break;
        }
        h.commit(rows(10 + i, 3_000));
    }
    assert_eq!(
        h.created.get(before..).and_then(<[u64]>::first),
        Some(&(64 * MIB))
    );
}

/// Segment 2 (`segment_size`) in use after a quiet seal, segment 3 created ahead at the floor.
fn short_spare(segment_size: u64) -> H {
    let mut h = H::new(WriterConfig {
        segment_size,
        ..cfg()
    });
    h.commit(rows(1, 10));
    h.seal_by_time();
    assert_eq!(h.created, vec![segment_size, segment_size, SEGMENT_FLOOR]);
    h
}

/// About 4.5 MiB in the log: longer than a segment at the floor holds.
fn long_call(seed: u64) -> Vec<Item> {
    rows(seed, 16_000)
}

#[test]
fn a_batch_longer_than_a_short_spare_replaces_it_with_one_of_segment_size() {
    let mut h = short_spare(8 * MIB);
    h.commit(long_call(2));
    let id = h.submit(long_call(3));
    h.step();
    assert_eq!(
        h.w.waiting(),
        None,
        "the replacement was created in the same round"
    );
    assert_eq!(h.created, vec![8 * MIB, 8 * MIB, SEGMENT_FLOOR, 8 * MIB]);
    let files = segment_files(&h.fs);
    assert!(!files.contains_key(&3), "the short spare is deleted");
    h.drain();
    assert!(matches!(h.done[&id], Ok(a) if a.first.sequence > 10));
    assert!(!segment_files(&h.fs)[&4].0.sealed);
    assert_eq!(h.acked(), h.calls.len());
    assert_prefix_stored(&h.fs, &acked_items(&h));
    // Once the replacement exists, creations follow the load again.
    for i in 0..2 {
        h.commit(rows(10 + i, 10));
        h.seal_by_time();
    }
    assert_eq!(h.created.last(), Some(&SEGMENT_FLOOR));
}

#[test]
fn a_batch_longer_than_a_short_spare_waits_while_the_replacement_is_created() {
    let mut h = short_spare(8 * MIB);
    h.commit(long_call(2));
    h.submit(long_call(3));
    let s = h.w.step(h.now, h.wall(), &mut h.q);
    assert!(s.done.is_empty());
    assert_eq!(h.w.waiting(), Some(Wait::NoSegment));
    let req = h.w.segment_request(h.wall()).unwrap();
    assert_eq!(req.len, 8 * MIB);
    assert_eq!(
        req.discard.as_ref().and_then(|p| p.file_name()),
        Some(seg_name(3).as_ref())
    );
    assert!(
        h.w.segment_request(h.wall()).is_none(),
        "one creation at a time"
    );
}

#[test]
fn a_spare_at_segment_size_is_taken_even_for_a_batch_longer_than_it() {
    let mut h = H::new(WriterConfig {
        segment_size: 2 * MIB,
        ..cfg()
    });
    h.commit(rows(1, 10));
    let id = h.commit(long_call(2));
    assert!(h.done[&id].is_ok());
    assert!(h.created.iter().all(|&l| l == 2 * MIB));
}

#[test]
fn a_failed_removal_of_a_short_spare_makes_the_store_read_only() {
    let mut h = short_spare(8 * MIB);
    h.commit(long_call(2));
    h.fs.fail_nth(
        MemOp::Remove,
        &seg_name(3),
        0,
        io::ErrorKind::PermissionDenied,
    );
    let id = h.submit(long_call(3));
    h.drain();
    assert!(h.w.fault().is_some());
    h.step();
    assert!(matches!(h.done.get(&id), Some(Err(CommitError::ReadOnly))));
    assert!(segment_files(&h.fs).contains_key(&3));
    assert!(
        !segment_files(&h.fs).contains_key(&4),
        "nothing is created after the fault"
    );
}

/// The numbers of operations to crash after, from `from` to the end of `ops`: every one, but one in 16 among the
/// alike writes of a zero-fill, past its first two and before its last two.
fn crash_points(ops: &[OpRecord], from: usize) -> impl Iterator<Item = usize> {
    let inner = |n: usize| {
        n >= 2
            && ops.get(n - 2..n + 3).is_some_and(|w| {
                w.iter()
                    .all(|o| o.op == MemOp::Write && o.path == w[0].path)
            })
    };
    (from..ops.len()).filter(move |&n| n % 16 == 0 || !inner(n))
}

#[test]
fn a_crash_at_each_step_of_replacing_a_short_spare_recovers_every_acknowledged_call() {
    let mut whole = short_spare(8 * MIB);
    whole.commit(long_call(2));
    whole.fs.clear_ops();
    whole.submit(long_call(3));
    whole.drain();
    let ops = whole.fs.ops();
    let mut steps = 0;
    for n in crash_points(&ops, 0).chain(ops.len()..) {
        let mut h = short_spare(8 * MIB);
        h.commit(long_call(2));
        h.fs.clear_ops();
        h.fs.crash_after(n);
        h.submit(long_call(3));
        h.drain();
        let crashed = h.fs.crashed();
        let acked = acked_items(&h);
        let (fs, cfg, now) = (h.fs.clone(), h.cfg.clone(), h.now);
        drop(h);
        fs.power_loss();
        fs.restart();
        let mut r = H::open_on(NEXT_BOOT, fs, cfg, now);
        assert_prefix_stored(&r.fs, &acked);
        // The reopened writer takes a long batch at once or after a creation of `segment_size`.
        let id = r.commit(long_call(4));
        assert!(r.done[&id].is_ok(), "crash after {n} operations");
        steps = n;
        if !crashed {
            break;
        }
    }
    assert_eq!(steps, ops.len() + 1, "the path has its steps");
}

#[test]
fn a_crash_while_creating_a_short_spare_leaves_a_partial_file_the_next_start_deletes() {
    let mut whole = H::new(cfg());
    whole.commit(rows(1, 10));
    whole.fs.clear_ops();
    whole.seal_by_time();
    let ops = whole.fs.ops();
    for n in crash_points(&ops, 3) {
        let mut h = H::new(cfg());
        h.commit(rows(1, 10));
        h.fs.crash_after(n);
        h.seal_by_time();
        assert!(h.fs.crashed());
        let (fs, cfg, now) = (h.fs.clone(), h.cfg.clone(), h.now);
        drop(h);
        fs.restart();
        let r = H::open(fs, cfg, now);
        for (id, (name, len)) in segment_files(&r.fs) {
            if !name.sealed && id > 2 {
                assert_eq!(len, SEG, "only a creation of the new start is left ({n})");
            }
        }
        assert_eq!(stored_items(&r.fs), rows(1, 10));
    }
}

#[test]
fn reopening_a_log_of_mixed_segment_lengths_recovers_and_keeps_writing() {
    let mut h = short_spare(SEG);
    h.commit(rows(2, 100));
    h.seal_by_time();
    // Segment 3, created at the floor, is in use and holds a batch; segment 4 is ahead at the floor.
    h.commit(rows(3, 100));
    assert_eq!(segment_files(&h.fs)[&3].1, SEGMENT_FLOOR);
    assert_eq!(*h.created.last().unwrap(), SEGMENT_FLOOR);
    assert_eq!(h.acked(), h.calls.len());
    let prior = acked_items(&h);
    let (fs, cfg, now) = (h.fs.clone(), h.cfg.clone(), h.now);
    drop(h);
    fs.power_loss();
    fs.restart();
    let mut r = H::open_on(NEXT_BOOT, fs, cfg, now);
    assert_prefix_stored(&r.fs, &prior);
    let files = segment_files(&r.fs);
    assert_eq!(files[&3].1, SEGMENT_FLOOR, "the short segment in use stays");
    assert!(
        !files.contains_key(&4),
        "a short unused segment is not kept (Q-3600 (b))"
    );
    for i in 0..20 {
        r.commit(rows(100 + i, 1_000));
    }
    assert_eq!(r.acked(), 20);
    let files = segment_files(&r.fs);
    assert!(
        files[&3].0.sealed,
        "the short segment filled, rolled and sealed"
    );
    // The start on another boot wrote its recovery entry between them (`docs/spec.md` §3 Recovery rule 3).
    let mut want = stored_items(&r.fs);
    let entry = want.remove(prior.len());
    assert!(
        matches!(&entry, Item::Entry(e) if matches!(**e, Entry::Recovery(_))),
        "{entry:?}"
    );
    let facts: Vec<Item> = prior.iter().cloned().chain(acked_items(&r)).collect();
    assert_eq!(want, facts);
    want.insert(prior.len(), entry);
    // A reader in another process reads every batch, across segments of each length.
    let clock = Arc::new(TestClock::default());
    *clock.0.lock().unwrap() = r.now;
    r.w.shutdown(r.now).unwrap();
    let mut reader = LogReader::open(ReaderConfig::new(
        dir(),
        Arc::new(r.fs.clone()),
        clock,
        Some(NEXT_BOOT),
        [3; 16],
    ))
    .unwrap();
    let mut read = Vec::new();
    for e in reader.refresh().unwrap().events {
        match e {
            ReadEvent::Batch(b) => read.extend(b.content.items),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(read, want);
}

#[test]
fn a_short_segment_in_use_recovers_a_torn_tail_after_a_power_loss() {
    let mut h = short_spare(SEG);
    h.commit(rows(2, 100));
    h.seal_by_time();
    h.commit(rows(3, 100));
    let acked = acked_items(&h);
    h.fs.crash_after(1);
    h.submit(rows(4, 100));
    h.drain();
    let (fs, cfg, now) = (h.fs.clone(), h.cfg.clone(), h.now);
    drop(h);
    fs.power_loss_partial(7);
    fs.restart();
    let mut r = H::open_on(NEXT_BOOT, fs, cfg, now);
    assert_prefix_stored(&r.fs, &acked);
    let id = r.commit(rows(5, 10));
    assert!(r.done[&id].is_ok());
    let bytes = r.fs.read(&dir().join("log").join(seg_name(3))).unwrap();
    assert_eq!(bytes.len() as u64, SEGMENT_FLOOR);
    assert!(FileHeader::decode(&bytes).unwrap().base_sequence > 0);
}

#[derive(Clone, Debug)]
enum Load {
    /// Rows committed within one seal interval, in calls of at most 2,000.
    Interval(usize),
    /// One call longer than a segment at the floor holds.
    Burst,
}

fn load() -> impl Strategy<Value = Load> {
    prop_oneof![
        3 => (0usize..=6_000).prop_map(Load::Interval),
        1 => Just(Load::Burst),
    ]
}

/// A runner for a property whose cases each write megabytes: a 64th of the configured cases, from 16 to 160 (as
/// `scan_bound.rs` does; `PROPTEST_CASES` would override a `proptest!` block's own count).
fn heavy() -> TestRunner {
    TestRunner::new(ProptestConfig {
        cases: (ProptestConfig::default().cases / 64).clamp(16, 160),
        failure_persistence: None,
        ..ProptestConfig::default()
    })
}

// Over rate changes: every creation within [floor, segment_size] and a multiple of 4,096; every
// call acknowledged; the zero-fill at most four times the bytes committed plus two floors a seal, plus
// `segment_size` for the start's creation and for each replacement of a short spare.
#[test]
fn creations_follow_rate_changes_within_their_bounds() {
    heavy()
        .run(&prop::collection::vec(load(), 1..6), |loads| {
            let mut h = H::new(WriterConfig {
                segment_size: 8 * MIB,
                ..cfg()
            });
            let mut seed = 0;
            let mut seals = 0u64;
            for l in &loads {
                match l {
                    Load::Interval(n) => {
                        let mut left = *n;
                        while left > 0 {
                            let k = left.min(2_000);
                            seed += 1;
                            h.commit(rows(seed, k));
                            left -= k;
                        }
                    }
                    Load::Burst => {
                        seed += 1;
                        h.commit(long_call(seed));
                    }
                }
                h.seal_by_time();
                seals += 1;
            }
            prop_assert!(h.w.fault().is_none());
            prop_assert_eq!(h.acked(), h.calls.len());
            for &len in &h.created {
                prop_assert!(
                    (SEGMENT_FLOOR..=8 * MIB).contains(&len) && len.is_multiple_of(4096),
                    "{}",
                    len
                );
            }
            let committed = h.w.stats().bytes;
            let zeros = zero_filled(&h.fs.ops());
            prop_assert_eq!(zeros, h.created.iter().sum::<u64>());
            let bound =
                4 * committed + 2 * SEGMENT_FLOOR * (seals + 1) + 8 * MIB * (1 + h.replaced);
            prop_assert!(
                zeros <= bound,
                "{} zero-filled for {} committed",
                zeros,
                committed
            );
            Ok(())
        })
        .unwrap();
}
