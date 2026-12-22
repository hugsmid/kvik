//! The positions above the series directory (`format.md` A.18 Cadence, Q-12706): bounded on the real threads while
//! nothing seals and no timer runs.

mod dirs_rig;

use std::time::Instant;

use dirs_rig::*;
use kvik_log::writer::Log;

/// Entries as of the limit asked for.
#[derive(Debug)]
struct Current;

impl SealHook for Current {
    fn series(&self, limit: Position, written_at: i64) -> Option<SeriesEntries> {
        Some(SeriesEntries {
            through: limit,
            judged_at: written_at,
            entries: Vec::new(),
        })
    }
}

fn covered(fs: &MemFs) -> u64 {
    read_latest(fs, &dir(), Family::Series, |b| {
        SeriesDirectory::decode(b, &STORE_ID)
    })
    .unwrap()
    .map_or(0, |(_, d)| d.through.sequence)
}

fn until(what: &str, f: impl Fn() -> bool) {
    let at = Instant::now();
    while !f() {
        assert!(at.elapsed() < Duration::from_secs(20), "never {what}");
        std::thread::sleep(MS);
    }
}

fn store(fs: &MemFs) -> StoreDir {
    let new = NewStore {
        store_id: STORE_ID,
        created_at: T0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "kvik test".into(),
    };
    StoreDir::open(Arc::new(fs.clone()), &dir(), Some(&new)).unwrap()
}

const CALL: u64 = 1 << 14;

/// A log on its threads whose clock only the test moves, so that neither the timed mark sync nor the one-second look
/// at the health runs the directories: only a wake does.
fn bulk(fs: &MemFs, hook: Arc<dyn SealHook>) -> (Log, Arc<ManualClock>) {
    let cfg = WriterConfig {
        disk_critical: 0,
        disk_low_bytes: 0,
        min_sync_interval: Duration::ZERO,
        mark_sync: MarkSync::Interval(Duration::from_secs(3_600)),
        ..WriterConfig::default()
    };
    let w = LogWriter::open(store(fs), cfg, Some([1; 16]), Duration::ZERO, T0).unwrap();
    let opts = DirectoryOptions {
        hook: Some(hook),
        status_interval: None,
    };
    let clock = Arc::new(ManualClock::default());
    let log = Log::start_with(w, clock.clone(), Some(opts)).unwrap();
    (log, clock)
}

fn load(log: &Log, from: u64, to: u64) {
    for n in (from..to).step_by(CALL as usize) {
        let items = (0..CALL)
            .map(|k| fact(1, (n + k) as i64, Quality::Good))
            .collect();
        log.submit(items).unwrap().wait().unwrap();
    }
}

#[test]
fn a_bulk_load_in_one_open_segment_is_covered_without_a_seal_or_a_timer() {
    let fs = MemFs::new();
    let (log, clock) = bulk(&fs, Arc::new(Current));
    for k in 1..=4 {
        load(&log, (k - 1) * SERIES_POSITIONS, k * SERIES_POSITIONS);
        until("covered", || covered(&fs) >= k * SERIES_POSITIONS);
        clock.advance(100 * MS);
    }
    assert_eq!(log.stats().sealed_segments, 0);
    log.shutdown().unwrap();
}

/// Holds the thread that asks for the second directory until released.
#[derive(Debug, Default)]
struct Held {
    asked: std::sync::atomic::AtomicU64,
    released: std::sync::atomic::AtomicBool,
}

impl SealHook for Held {
    fn series(&self, limit: Position, written_at: i64) -> Option<SeriesEntries> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.asked.fetch_add(1, SeqCst) == 1 {
            until("released", || self.released.load(SeqCst));
        }
        Current.series(limit, written_at)
    }
}

#[test]
fn a_load_that_passes_the_next_bound_while_a_directory_is_written_and_then_stops_is_covered() {
    use std::sync::atomic::Ordering::SeqCst;
    let fs = MemFs::new();
    let hook = Arc::new(Held::default());
    let (log, clock) = bulk(&fs, hook.clone());
    load(&log, 0, SERIES_POSITIONS);
    until("covered", || covered(&fs) >= SERIES_POSITIONS);
    clock.advance(100 * MS);
    load(&log, SERIES_POSITIONS, 2 * SERIES_POSITIONS);
    until("asked", || hook.asked.load(SeqCst) == 2);
    load(&log, 2 * SERIES_POSITIONS, 3 * SERIES_POSITIONS);
    clock.advance(100 * MS);
    hook.released.store(true, SeqCst);
    until("covered", || covered(&fs) >= 3 * SERIES_POSITIONS);
    log.shutdown().unwrap();
}

fn at(sequence: u64) -> Position {
    Position {
        generation: 0,
        sequence,
    }
}

fn start_with(series_positions: u64) -> DirectoryStart {
    DirectoryStart {
        generation: 0,
        stamp: None,
        reset_after: None,
        prior_stamp: None,
        segment_size: 64 << 20,
        disk_critical: 0,
        series_bytes: SERIES_BYTES,
        series_positions,
        restored: Vec::new(),
    }
}

fn directories(fs: &MemFs, hook: Arc<dyn SealHook>, series_positions: u64) -> Directories {
    let start = start_with(series_positions);
    let opts = DirectoryOptions {
        hook: Some(hook),
        status_interval: None,
    };
    Directories::new(Arc::new(fs.clone()), &dir(), STORE_ID, start, opts)
}

fn series_written(fs: &MemFs) -> u64 {
    read_latest(fs, &dir(), Family::Series, |b| {
        SeriesDirectory::decode(b, &STORE_ID)
    })
    .unwrap()
    .map_or(0, |(f, _)| f.file_id)
}

/// A seal every five minutes, the default, as at any home rate.
fn six_hours(per_second: u64, series_positions: u64) -> u64 {
    let fs = MemFs::new();
    let mut d = directories(&fs, Arc::new(Current), series_positions);
    let mut sealed = 0;
    for s in 1..=6 * 3_600u64 {
        let synced = s * per_second;
        if s % 300 == 0 {
            d.sealed(SegmentRecord {
                file_id: s,
                generation: 0,
                has_entries: false,
                has_labels: false,
                first_sequence: sealed + 1,
                last_sequence: synced,
                first_commit_time: T0,
                last_commit_time: T0,
                fact_count: synced - sealed,
                len: 1 << 20,
                file_crc32c: 0,
                sha256: [0; 32],
            });
            sealed = synced;
        }
        d.run(at(synced), Duration::from_secs(s), T0);
    }
    series_written(&fs)
}

#[test]
fn a_home_rate_store_writes_no_more_series_directories_than_the_time_rule_asks_for() {
    for per_second in [38, 100, 250] {
        let n = six_hours(per_second, SERIES_POSITIONS);
        assert_eq!(n, six_hours(per_second, u64::MAX), "at {per_second}/s");
        assert_eq!(n, 24, "one every fifteen minutes at {per_second}/s");
    }
    assert!(six_hours(2_500, SERIES_POSITIONS) > 24);
}

#[test]
fn the_position_rule_writes_at_its_bound_and_not_before_while_the_starts_steps_are_unfinished() {
    let fs = MemFs::new();
    let mut d = directories(&fs, Arc::new(Current), 100);
    assert_eq!(
        d.series_due_at(),
        None,
        "the kept directory is not read yet"
    );
    d.run(at(99), Duration::ZERO, T0);
    assert_eq!((covered(&fs), d.series_due_at()), (0, Some(100)));
    d.run(at(100), MS, T0);
    assert!(!d.started());
    assert_eq!((covered(&fs), d.series_due_at()), (100, Some(200)));
    let now = Duration::from_secs(1);
    d.run(at(199), now, T0);
    assert_eq!(covered(&fs), 100);
    d.run(at(200), now, T0);
    assert_eq!(covered(&fs), 200);
}

/// Entries as of the last position of the generation before.
#[derive(Debug)]
struct Older;

impl SealHook for Older {
    fn series(&self, _: Position, written_at: i64) -> Option<SeriesEntries> {
        Current.series(at(500), written_at)
    }
}

#[test]
fn the_position_rule_counts_the_starts_generation_and_asks_nothing_without_a_hook() {
    let run = |hook: Option<Arc<dyn SealHook>>| {
        let start = DirectoryStart {
            generation: 1,
            ..start_with(100)
        };
        let opts = DirectoryOptions {
            hook,
            status_interval: None,
        };
        let fs = Arc::new(MemFs::new());
        let mut d = Directories::new(fs, &dir(), STORE_ID, start, opts);
        let synced = Position {
            generation: 1,
            sequence: 150,
        };
        d.run(synced, Duration::ZERO, T0);
        (d.series_through(), d.series_due_at())
    };
    assert_eq!(run(Some(Arc::new(Older))), (Some(at(500)), Some(100)));
    assert_eq!(run(None), (None, None));
}

/// Entries this many positions below the limit asked for.
#[derive(Debug)]
struct Lagging(u64);

impl SealHook for Lagging {
    fn series(&self, limit: Position, written_at: i64) -> Option<SeriesEntries> {
        Current.series(at(limit.sequence.saturating_sub(self.0)), written_at)
    }
}

#[test]
fn a_hook_behind_by_more_than_the_bound_is_written_at_most_ten_times_a_second() {
    let fs = MemFs::new();
    let mut d = directories(&fs, Arc::new(Lagging(500)), 100);
    let mut waits = Vec::new();
    for ms in 0..10_000u32 {
        let wait = d.run(at(1_000 + u64::from(ms)), ms * MS, T0);
        if d.started() {
            waits.push(wait);
        }
    }
    let n = series_written(&fs);
    assert!((90..=101).contains(&n), "{n} written");
    assert!(
        waits
            .iter()
            .all(|w| w.is_some_and(|w| !w.is_zero() && w <= 100 * MS))
    );
}

/// The mark, the seals and the times between runs at random: a run leaves at most the bound above the directory, and
/// the directory never passes the synced mark.
#[test]
fn positions_above_the_directory_stay_under_the_bound_at_any_rate() {
    let steps = prop::collection::vec((0u64..400, 100u64..2_000), 1..80);
    proptest!(|(steps in steps, bound in 1u64..300)| {
        let fs = MemFs::new();
        let mut d = directories(&fs, Arc::new(Current), bound);
        d.run(at(0), Duration::ZERO, T0);
        let (mut synced, mut now) = (0, Duration::ZERO);
        for (n, ms) in steps {
            synced += n;
            now += Duration::from_millis(ms);
            d.run(at(synced), now, T0);
            prop_assert!(covered(&fs) <= synced);
            prop_assert!(synced - covered(&fs) < bound);
        }
    });
}

#[test]
fn a_series_directory_of_a_newer_version_is_never_due() {
    let fs = MemFs::new();
    directories(&fs, Arc::new(Current), 100).run(at(150), Duration::ZERO, T0);
    let (_, p) = directory::generations(&fs, &dir(), Family::Series).remove(0);
    let mut bytes = fs.read(&p).unwrap();
    let mut h = kvik_log::header::FileHeader::decode(&bytes).unwrap();
    h.format_major = 2;
    bytes[..64].copy_from_slice(&h.encode());
    fs.remove_file(&p).unwrap();
    let f = fs.open(&p, kvik_log::fs::OpenMode::CreateNew).unwrap();
    f.write_at(&bytes, 0).unwrap();
    let mut d = directories(&fs, Arc::new(Current), 100);
    d.run(at(1_000), Duration::ZERO, T0);
    assert_eq!((d.series_due_at(), d.series_through()), (None, None));
}
