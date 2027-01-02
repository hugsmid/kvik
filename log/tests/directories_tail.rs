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
            lost: None,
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

/// A log on its threads whose clock stands still, so that neither the timed mark sync nor the one-second look
/// at the health runs the directories: only a wake does.
fn bulk(fs: &MemFs, hook: Arc<dyn SealHook>) -> Log {
    bulk_on(fs, hook, Arc::new(ManualClock::default()))
}

fn bulk_on(fs: &MemFs, hook: Arc<dyn SealHook>, clock: Arc<dyn Clock>) -> Log {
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
    Log::start_with(w, clock, Some(opts)).unwrap()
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
    let log = bulk(&fs, Arc::new(Current));
    let mut woken = 0;
    for k in 1..=4 {
        load(&log, (k - 1) * SERIES_POSITIONS, k * SERIES_POSITIONS);
        until("covered", || covered(&fs) >= k * SERIES_POSITIONS);
        if k == 1 {
            woken = log.watch().wakes().maint;
        }
    }
    assert_eq!(log.stats().sealed_segments, 0);
    // `kvik-maint` also looks for work on its own once a second, which would hide a wake that is not sent.
    assert!(log.watch().wakes().maint > woken);
    log.shutdown().unwrap();
}

/// A clock that stands still and holds up every thread but `kvik-maint` at each look, so that `kvik-maint`, woken
/// inside a turn of the writer, reads the statistics before the turn ends.
#[derive(Debug)]
struct SlowTurns;

impl Clock for SlowTurns {
    fn monotonic(&self) -> Duration {
        if std::thread::current().name() != Some("kvik-maint") {
            std::thread::sleep(MS);
        }
        Duration::ZERO
    }
    fn wall(&self) -> i64 {
        T0
    }
}

#[test]
fn each_directory_of_the_position_rule_syncs_the_mark_once_while_the_load_runs_on() {
    let fs = MemFs::new();
    let log = bulk_on(&fs, Arc::new(Current), Arc::new(SlowTurns));
    // The first commit of a segment syncs the mark itself.
    load(&log, 0, CALL);
    let before = log.stats().mark_syncs;
    let end = 6 * SERIES_POSITIONS;
    let calls: Vec<_> = (CALL..end)
        .step_by(CALL as usize)
        .map(|n| {
            let items = (0..CALL)
                .map(|k| fact(1, (n + k) as i64, Quality::Good))
                .collect();
            log.submit(items).unwrap()
        })
        .collect();
    for c in calls {
        c.wait().unwrap();
    }
    // Nothing is due below the bound, so no sync is under way.
    until("covered", || end - covered(&fs) < SERIES_POSITIONS);
    assert_eq!(log.stats().mark_syncs - before, series_written(&fs));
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
    let log = bulk(&fs, hook.clone());
    load(&log, 0, SERIES_POSITIONS);
    until("covered", || covered(&fs) >= SERIES_POSITIONS);
    load(&log, SERIES_POSITIONS, 2 * SERIES_POSITIONS);
    until("asked", || hook.asked.load(SeqCst) == 2);
    load(&log, 2 * SERIES_POSITIONS, 3 * SERIES_POSITIONS);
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

fn sealed_through(d: &mut Directories, generation: u32, last: u64, len: u64) {
    d.sealed(SegmentRecord {
        file_id: 1,
        generation,
        has_entries: false,
        has_labels: false,
        first_sequence: 1,
        last_sequence: last,
        first_commit_time: T0,
        last_commit_time: T0,
        fact_count: last,
        len,
        file_crc32c: 0,
        sha256: [0; 32],
    });
}

#[test]
fn the_position_rule_counts_the_starts_generation_and_asks_nothing_without_a_hook() {
    let of = |hook: Option<Arc<dyn SealHook>>| {
        let start = DirectoryStart {
            generation: 1,
            ..start_with(100)
        };
        let opts = DirectoryOptions {
            hook,
            status_interval: None,
        };
        Directories::new(Arc::new(MemFs::new()), &dir(), STORE_ID, start, opts)
    };
    let synced = Position {
        generation: 1,
        sequence: 150,
    };
    let mut d = of(Some(Arc::new(Older)));
    let settle = |d: &mut Directories| {
        for s in 0..600 {
            d.run(synced, Duration::from_secs(s), T0);
        }
        (d.series_through(), d.series_due_at())
    };
    assert_eq!(
        settle(&mut d),
        (None, Some(100)),
        "not written for the rule"
    );
    sealed_through(&mut d, 1, 150, SERIES_BYTES);
    assert_eq!(settle(&mut d), (Some(at(500)), Some(100)));
    let mut d = of(None);
    assert_eq!(settle(&mut d), (None, None));
}

/// Entries as of a position the test moves, up to the limit asked for, with the times it was asked.
#[derive(Debug, Default)]
struct Standing(std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64);

impl Standing {
    fn stand_at(&self, sequence: u64) {
        self.0.store(sequence, std::sync::atomic::Ordering::SeqCst);
    }
}

impl SealHook for Standing {
    fn series(&self, limit: Position, written_at: i64) -> Option<SeriesEntries> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let stand = self.0.load(std::sync::atomic::Ordering::SeqCst);
        Current.series(at(stand.min(limit.sequence)), written_at)
    }
}

/// The start's steps done, with nothing durable yet.
fn started(d: &mut Directories) {
    while !d.started() {
        d.run(at(0), Duration::ZERO, T0);
    }
}

#[test]
fn a_hook_short_of_the_due_position_has_nothing_written_until_it_catches_up_without_a_commit() {
    let fs = MemFs::new();
    let hook = Arc::new(Standing::default());
    let mut d = directories(&fs, hook.clone(), 100);
    started(&mut d);
    let mut now = Duration::ZERO;
    for stand in 1..100 {
        hook.stand_at(stand);
        let wait = d.run(at(1_000), now, T0).unwrap();
        assert!(!wait.is_zero() && wait <= Duration::from_secs(60));
        now += wait;
        assert_eq!(series_written(&fs), 0, "the hook at {stand}");
    }
    hook.stand_at(100);
    let limit = now + Duration::from_secs(60);
    while series_written(&fs) == 0 {
        assert!(now <= limit, "never written");
        now += d.run(at(1_000), now, T0).unwrap();
    }
    assert_eq!((series_written(&fs), covered(&fs)), (1, 100));
    assert_eq!(d.series_due_at(), Some(200));
}

#[test]
fn a_hook_that_trails_the_mark_has_one_directory_written_for_each_bound_it_advances() {
    let fs = MemFs::new();
    let hook = Arc::new(Standing::default());
    let mut d = directories(&fs, hook.clone(), 100);
    started(&mut d);
    for step in 1..=1_000u32 {
        hook.stand_at(u64::from(step));
        d.run(at(500 + u64::from(step)), step * 10 * MS, T0);
    }
    let n = series_written(&fs);
    assert!((5..=10).contains(&n), "{n} written for 10 bounds");
    let asked = hook.1.load(std::sync::atomic::Ordering::SeqCst);
    assert!(asked <= 10 * n, "asked {asked} times in 1,000 runs");
}

/// A reader relies on the sealed-bytes rule (`format.md` A.18 Cadence), so it takes any progress of the hook.
#[test]
fn a_wait_of_the_position_rule_does_not_hold_back_the_sealed_bytes_rule() {
    let fs = MemFs::new();
    let hook = Arc::new(Standing::default());
    let mut d = directories(&fs, hook.clone(), 100);
    started(&mut d);
    hook.stand_at(50);
    let mut now = Duration::ZERO;
    for _ in 0..8 {
        now += d.run(at(1_000), now, T0).unwrap();
    }
    d.run(at(1_000), now, T0);
    assert_eq!(series_written(&fs), 0);
    sealed_through(&mut d, 0, 1_000, 2 * SERIES_BYTES);
    d.run(at(1_000), now + MS, T0);
    assert_eq!(covered(&fs), 50);
}

#[test]
fn a_shorter_wait_of_the_position_rule_wakes_nothing_inside_a_wait_of_the_series_directory() {
    let fs = MemFs::new();
    let hook = Arc::new(Standing::default());
    let mut d = directories(&fs, hook.clone(), 100);
    started(&mut d);
    assert_eq!(d.run(at(1_000), Duration::ZERO, T0), Some(100 * MS));
    hook.stand_at(50);
    assert_eq!(d.run(at(1_000), 100 * MS, T0), Some(100 * MS));
    // The sealed-bytes rule asks a hook that has nothing, while the position rule still waits 99 ms.
    hook.stand_at(0);
    sealed_through(&mut d, 0, 1_000, 2 * SERIES_BYTES);
    assert_eq!(d.run(at(1_000), 101 * MS, T0), Some(200 * MS));
    assert_eq!(series_written(&fs), 0);
}

#[test]
fn a_due_directory_not_written_is_tried_again_before_a_start_that_backs_off() {
    let fs = MemFs::new();
    for _ in 0..8 {
        let kind = std::io::ErrorKind::PermissionDenied;
        fs.fail_nth(kvik_log::fs::FaultOp::ReadDir, "store/log", 0, kind);
    }
    let hook = Arc::new(Standing::default());
    let mut d = directories(&fs, hook.clone(), 100);
    let mut now = Duration::ZERO;
    let mut wait = Duration::ZERO;
    while wait < Duration::from_secs(5) {
        now += wait;
        wait = d.run(at(0), now, T0).unwrap();
        assert!(!d.started());
    }
    assert_eq!(d.run(at(100), now, T0), Some(100 * MS));
}

/// Entries of this many series, as of the limit asked for.
#[derive(Debug)]
struct Series(u32);

impl SealHook for Series {
    fn series(&self, limit: Position, written_at: i64) -> Option<SeriesEntries> {
        let entries = (1..=self.0).map(|series_id| SeriesEntry {
            series_id,
            ..SeriesEntry::default()
        });
        Some(SeriesEntries {
            entries: entries.collect(),
            ..Current.series(limit, written_at)?
        })
    }
}

#[test]
fn the_bound_is_sixteen_positions_an_entry_of_the_last_directory_written_or_kept() {
    for (entries, bound) in [(1, 100), (6, 100), (7, 112), (1_000, 16_000)] {
        let fs = MemFs::new();
        let mut d = directories(&fs, Arc::new(Series(entries)), 100);
        started(&mut d);
        assert_eq!(d.series_due_at(), Some(100), "none written yet");
        d.run(at(100), MS, T0);
        assert_eq!(d.series_due_at(), Some(100 + bound), "{entries} written");
        d.run(at(99 + bound), 2 * MS, T0);
        assert_eq!(series_written(&fs), 1);
        d.run(at(100 + bound), 3 * MS, T0);
        assert_eq!((series_written(&fs), covered(&fs)), (2, 100 + bound));

        let mut d = directories(&fs, Arc::new(Series(entries)), 100);
        started(&mut d);
        assert_eq!(d.series_due_at(), Some(100 + 2 * bound), "{entries} kept");
    }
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
