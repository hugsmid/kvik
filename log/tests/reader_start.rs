//! A reader that starts after a position (a series directory's `through`, `format.md` A.18) and one brought to
//! another reader's cut: what each returns against a reader that reads the whole log.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use kvik_log::content::Item;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::{DirEntry, Fs, FsFile, MemFs, OpenMode};
use kvik_log::reader::{LogReader, ReadBatch, ReadEvent, ReaderConfig, Wanted};
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::{Log, LogWriter, Position, SystemClock, WriterConfig};

const T0: i64 = 1_767_225_600_000_000_000;

fn new_store() -> NewStore {
    NewStore {
        store_id: [4; 16],
        created_at: T0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "kvik test".into(),
    }
}

fn start(fs: &MemFs) -> Log {
    start_on(fs, 1)
}

fn start_on(fs: &MemFs, boot: u8) -> Log {
    let fs: Arc<dyn Fs> = Arc::new(fs.clone());
    let store = StoreDir::open(fs, Path::new("s"), Some(&new_store())).unwrap();
    let cfg = WriterConfig {
        segment_size: 16 << 10,
        max_batch_bytes: 4 << 10,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        ..WriterConfig::default()
    };
    let w = LogWriter::open(store, cfg, Some([boot; 16]), Duration::ZERO, T0).unwrap();
    Log::start(w, Arc::new(SystemClock::default())).unwrap()
}

fn fact(series: u32, t: i64) -> Item {
    Item::Fact(FactRow {
        series_id: series,
        t: T0 + t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64(t as u64),
        changed_at: None,
    })
}

/// A log of `calls` calls of 1 to 7 facts over several sealed segments.
fn written(calls: i64) -> MemFs {
    let fs = MemFs::new();
    let log = start(&fs);
    for k in 0..calls {
        let items = (0..1 + k % 7).map(|j| fact(j as u32, k * 10 + j)).collect();
        log.submit(items).unwrap().wait().unwrap();
    }
    log.shutdown().unwrap();
    fs
}

fn reader(fs: &MemFs, id: u8) -> LogReader {
    let clock = Arc::new(SystemClock::default());
    LogReader::open(ReaderConfig::new(
        "s",
        Arc::new(fs.clone()),
        clock,
        Some([1; 16]),
        [id; 16],
    ))
    .unwrap()
}

fn batches(events: &[ReadEvent]) -> Vec<ReadBatch> {
    events
        .iter()
        .filter_map(|e| match e {
            ReadEvent::Batch(b) => Some(b.clone()),
            _ => None,
        })
        .collect()
}

fn segments(fs: &MemFs) -> usize {
    fs.paths()
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "kvl" || e == "open"))
        .count()
}

#[test]
fn a_reader_started_after_a_position_returns_exactly_the_batches_above_it() {
    let fs = written(400);
    assert!(segments(&fs) >= 4, "{} segments", segments(&fs));
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let mut afters: Vec<Position> = whole.iter().step_by(13).map(|b| b.last).collect();
    afters.push(whole.last().unwrap().last);
    for (k, after) in afters.into_iter().enumerate() {
        let mut r = reader(&fs, 10 + k as u8);
        assert!(r.start_after(after).unwrap(), "{after:?}");
        let u = r.refresh().unwrap();
        assert!(
            u.events.iter().all(|e| matches!(e, ReadEvent::Batch(_))),
            "{:?}",
            u.events
        );
        let want: Vec<ReadBatch> = whole.iter().filter(|b| b.last > after).cloned().collect();
        assert_eq!(batches(&u.events), want, "after {after:?}");
        assert_eq!(u.state.durable, whole.last().unwrap().last);
    }
}

#[test]
fn a_started_reader_reads_only_the_segments_from_the_one_holding_the_next_position() {
    let fs = written(400);
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let last = whole.last().unwrap();
    // The last batch's own segment is the only one read for anything above the batch before it.
    let before = whole[whole.len() - 2].last;
    let mut r = reader(&fs, 10);
    assert!(r.start_after(before).unwrap());
    let u = r.refresh().unwrap();
    assert_eq!(batches(&u.events), vec![last.clone()]);
    assert!(
        r.kept_bytes() <= 32 << 10,
        "{} bytes kept, at most one segment",
        r.kept_bytes()
    );
}

#[test]
fn a_start_after_is_refused_after_a_refresh_and_for_another_generation_or_a_position_above_the_mark()
 {
    let fs = written(30);
    let mut r = reader(&fs, 9);
    let durable = r.state().durable;
    let above = Position {
        sequence: durable.sequence + 1,
        ..durable
    };
    assert!(!r.start_after(above).unwrap());
    let other = Position {
        generation: durable.generation + 1,
        sequence: 1,
    };
    assert!(!r.start_after(other).unwrap());
    let all = batches(&r.refresh().unwrap().events);
    assert_eq!(all.last().unwrap().last, durable);
    assert!(!r.start_after(all[0].last).unwrap());
    // A reader whose start was refused reads the whole log.
    let mut fresh = reader(&fs, 10);
    assert!(!fresh.start_after(above).unwrap());
    assert_eq!(batches(&fresh.refresh().unwrap().events), all);
}

#[test]
fn a_started_reader_follows_what_is_written_after_it() {
    let fs = written(40);
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let after = whole[whole.len() / 2].last;
    let mut r = reader(&fs, 10);
    assert!(r.start_after(after).unwrap());
    let mut got = batches(&r.refresh().unwrap().events);
    let log = start(&fs);
    for k in 0..40 {
        log.submit(vec![fact(1, 10_000 + k)])
            .unwrap()
            .wait()
            .unwrap();
        if k % 9 == 0 {
            got.extend(batches(&r.refresh().unwrap().events));
        }
    }
    log.shutdown().unwrap();
    got.extend(batches(&r.refresh().unwrap().events));
    let all = batches(&reader(&fs, 11).refresh().unwrap().events);
    let want: Vec<ReadBatch> = all.into_iter().filter(|b| b.last > after).collect();
    assert_eq!(got, want);
}

#[test]
fn a_refresh_upto_returns_nothing_above_it_and_resumes_there() {
    let fs = written(80);
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let cut = whole[whole.len() / 3].last;
    let mut r = reader(&fs, 10);
    let mut got = Vec::new();
    loop {
        let (u, more) = r.refresh_upto(5, cut).unwrap();
        got.extend(batches(&u.events));
        if !more {
            break;
        }
    }
    let want: Vec<ReadBatch> = whole.iter().filter(|b| b.last <= cut).cloned().collect();
    assert_eq!(got, want);
    let rest = batches(&r.refresh().unwrap().events);
    let want: Vec<ReadBatch> = whole.iter().filter(|b| b.last > cut).cloned().collect();
    assert_eq!(rest, want);
}

#[test]
fn a_lookup_reports_the_marks_reset_stamp_and_position() {
    let fs = written(20);
    let mut r = reader(&fs, 9);
    let st = r.refresh().unwrap().state;
    let l = r
        .lookup(
            &[Wanted {
                series_id: 0,
                from: i64::MIN,
                to: i64::MAX,
            }],
            &|_, _, _| false,
        )
        .unwrap();
    assert_eq!((l.durable, l.stamp), (st.durable, st.stamp));
    assert_eq!(l.facts.len(), 20);
}

#[test]
fn a_recovery_entry_at_or_below_the_start_voids_nothing_the_start_passes_over() {
    let fs = written(20);
    // A new boot: the start writes a recovery entry at the head of a new segment.
    fs.power_loss();
    fs.restart();
    let log = start_on(&fs, 2);
    for k in 0..5 {
        log.submit(vec![fact(1, 1_000 + k)])
            .unwrap()
            .wait()
            .unwrap();
    }
    log.shutdown().unwrap();
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let at = whole.iter().position(|b| b.recovery().is_some()).unwrap();
    assert!(whole[at].recovery().unwrap().after < whole[at].last.sequence);
    for after in [whole[at].last, whole[at + 2].last] {
        let mut r = reader(&fs, 10);
        assert!(r.start_after(after).unwrap());
        let u = r.refresh().unwrap();
        assert!(
            u.events.iter().all(|e| matches!(e, ReadEvent::Batch(_))),
            "after {after:?}: {:?}",
            u.events
        );
        let want: Vec<ReadBatch> = whole.iter().filter(|b| b.last > after).cloned().collect();
        assert_eq!(batches(&u.events), want);
    }
}

/// A reader never reads again a batch it returned: damage to one below its last that a later start records as a
/// lost range reaches a started reader, as it does one that read the log from its start, only through
/// [`LogReader::lost_ranges`], never as an event.
#[test]
fn a_range_a_restart_records_below_what_was_read_reaches_a_started_reader_only_as_a_lost_range() {
    let fs = written(20);
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let mut full = reader(&fs, 10);
    let mut started = reader(&fs, 11);
    assert!(started.start_after(whole[whole.len() - 6].last).unwrap());
    full.refresh().unwrap();
    started.refresh().unwrap();
    let target = &whole[whole.len() - 3];
    fs.power_loss();
    let segment = fs
        .paths()
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "kvl" || e == "open"))
        .find(|p| {
            p.to_string_lossy()
                .contains(&format!("{:016x}", target.file_id))
        })
        .unwrap();
    fs.poke(&segment, target.offset as usize + 40, b"XXXXXXXX");
    fs.restart();
    start_on(&fs, 2).shutdown().unwrap();
    let f = full.refresh().unwrap().events;
    let s = started.refresh().unwrap().events;
    assert!(s.iter().all(|e| matches!(e, ReadEvent::Batch(_))), "{s:?}");
    assert_eq!(batches(&s), batches(&f));
    let lost = started.lost_ranges();
    assert_eq!(lost, full.lost_ranges());
    assert!(
        lost.len() == 1
            && lost[0].first <= (target.first.generation, target.first.sequence)
            && (target.last.generation, target.last.sequence) <= lost[0].last,
        "{lost:?}"
    );
}

fn damage(fs: &MemFs, b: &ReadBatch) {
    let path = fs
        .paths()
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "kvl" || e == "open"))
        .find(|p| p.to_string_lossy().contains(&format!("{:016x}", b.file_id)))
        .unwrap();
    let at = usize::try_from(b.offset).unwrap() + 40;
    let byte = fs.read(&path).unwrap()[at];
    fs.poke(&path, at, &[!byte]);
}

fn corruptions(events: &[ReadEvent]) -> Vec<(u64, u64)> {
    events
        .iter()
        .filter_map(|e| match e {
            ReadEvent::Corruption {
                file_id, region, ..
            } => Some((*file_id, region.start)),
            _ => None,
        })
        .collect()
}

/// Q-1006: a region of the start's segment below `after` is still returned, before the first batch above it; a
/// reader continuing a series directory breaks its state on it.
#[test]
fn a_started_reader_returns_a_region_of_its_segment_below_after_before_the_first_batch() {
    let fs = written(60);
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let k = (2..whole.len() - 3)
        .rev()
        .find(|&k| whole[k - 1].file_id == whole[k + 2].file_id)
        .unwrap();
    damage(&fs, &whole[k - 1]);
    damage(&fs, &whole[k + 2]);
    let full = reader(&fs, 10).refresh().unwrap().events;
    assert_eq!(corruptions(&full).len(), 2, "{full:?}");
    let mut r = reader(&fs, 11);
    assert!(r.start_after(whole[k].last).unwrap());
    let events = r.refresh().unwrap().events;
    assert_eq!(corruptions(&events), corruptions(&full), "{events:?}");
    assert!(
        matches!(&events[0], ReadEvent::Corruption { .. }),
        "{events:?}"
    );
    assert!(
        matches!(&events[1], ReadEvent::Batch(b) if b.first == whole[k + 1].first),
        "{events:?}"
    );
    let at = full
        .iter()
        .position(|e| matches!(e, ReadEvent::Batch(b) if b.last == whole[k].last))
        .unwrap();
    assert_eq!(events[1..], full[at + 1..]);
}

/// Facts of each batch, with their positions, as `(series, t, position)`.
fn facts_of(b: &ReadBatch) -> Vec<(u32, i64, Position)> {
    let mut sequence = b.first.sequence;
    let mut out = Vec::new();
    for item in &b.content.items {
        if let Item::Fact(r) = item {
            out.push((
                r.series_id,
                r.t,
                Position {
                    generation: b.first.generation,
                    sequence,
                },
            ));
        }
        sequence += item.sequences();
    }
    out
}

#[test]
fn a_lookup_at_positions_reads_one_segment_each_and_finds_what_a_lookup_by_time_finds() {
    use kvik_log::reader::WantedAt;
    let fs = written(400);
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let picked: Vec<(u64, (u32, i64, Position))> = whole
        .iter()
        .step_by(37)
        .flat_map(|b| facts_of(b).into_iter().take(2).map(|f| (b.file_id, f)))
        .collect();
    let wanted: Vec<WantedAt> = picked
        .iter()
        .map(|(_, (s, t, p))| WantedAt {
            series_id: *s,
            t: *t,
            position: *p,
        })
        .collect();
    let mut r = reader(&fs, 10);
    let at = r.lookup_at(&wanted, &|_, _, _| false).unwrap();
    assert!(at.complete.iter().all(|c| *c));
    let mut segments: Vec<u64> = picked.iter().map(|(f, _)| *f).collect();
    segments.dedup();
    assert!(segments.len() >= 4, "{segments:?}");
    assert_eq!(at.segments_read, segments.len() as u64);
    for w in &wanted {
        assert!(
            at.facts
                .iter()
                .any(|f| f.position == w.position && f.row.t == w.t),
            "{w:?}"
        );
    }
    let by_time = r
        .lookup(
            &wanted
                .iter()
                .map(|w| Wanted {
                    series_id: w.series_id,
                    from: w.t,
                    to: w.t,
                })
                .collect::<Vec<_>>(),
            &|_, _, _| false,
        )
        .unwrap();
    assert_eq!(at.facts, by_time.facts);
}

#[test]
fn a_lookup_at_a_position_whose_segment_is_gone_never_finds_it_elsewhere() {
    use kvik_log::reader::WantedAt;
    let fs = written(400);
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let b = &whole[whole.len() / 2];
    let (s, t, p) = facts_of(b)[0];
    let gone = fs
        .paths()
        .into_iter()
        .find(|x| {
            x.to_string_lossy()
                .contains(&format!("{:016x}.kvl", b.file_id))
        })
        .unwrap();
    fs.remove_file(&gone).unwrap();
    let mut r = reader(&fs, 10);
    let at = r
        .lookup_at(
            &[WantedAt {
                series_id: s,
                t,
                position: p,
            }],
            &|_, _, _| false,
        )
        .unwrap();
    assert!(at.facts.iter().all(|f| f.position != p), "{:?}", at.facts);
}

#[test]
fn a_start_after_the_second_last_position_of_a_segment_reads_from_that_segment() {
    let fs = written(400);
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    // A batch whose successor, of one position, is the last batch of its segment: the next segment's base is two
    // above the start.
    let k = (0..whole.len() - 2)
        .find(|&k| {
            whole[k + 1].file_id == whole[k].file_id
                && whole[k + 2].file_id != whole[k].file_id
                && whole[k + 1].first == whole[k + 1].last
        })
        .expect("such a batch");
    let mut r = reader(&fs, 10);
    assert!(r.start_after(whole[k].last).unwrap());
    let got = batches(&r.refresh().unwrap().events);
    assert_eq!(got.first(), Some(&whole[k + 1]));
    assert_eq!(got.len(), whole.len() - k - 1);
}

#[test]
fn a_lookup_at_the_last_position_of_a_segment_reads_that_segment() {
    use kvik_log::reader::WantedAt;
    let fs = written(400);
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let wanted: Vec<WantedAt> = whole
        .windows(2)
        .filter(|w| w[0].file_id != w[1].file_id)
        .filter_map(|w| facts_of(&w[0]).last().copied())
        .map(|(s, t, p)| WantedAt {
            series_id: s,
            t,
            position: p,
        })
        .collect();
    assert!(wanted.len() >= 3, "{wanted:?}");
    for w in &wanted {
        assert!(whole.iter().any(|b| b.last == w.position));
    }
    let at = reader(&fs, 10)
        .lookup_at(&wanted, &|_, _, _| false)
        .unwrap();
    assert!(at.complete.iter().all(|c| *c));
    for w in &wanted {
        assert!(at.facts.iter().any(|f| f.position == w.position), "{w:?}");
    }
}

#[test]
fn a_lookup_at_a_position_in_a_damaged_segment_is_not_complete() {
    use kvik_log::reader::WantedAt;
    let fs = written(400);
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let b = &whole[whole.len() / 2];
    let (s, t, p) = facts_of(b)[0];
    let path = fs
        .paths()
        .into_iter()
        .find(|x| {
            x.to_string_lossy()
                .contains(&format!("{:016x}.kvl", b.file_id))
        })
        .unwrap();
    let at = usize::try_from(b.offset).unwrap() + 40;
    let byte = fs.read(&path).unwrap()[at];
    fs.poke(&path, at, &[!byte]);
    let got = reader(&fs, 10)
        .lookup_at(
            &[WantedAt {
                series_id: s,
                t,
                position: p,
            }],
            &|_, _, _| false,
        )
        .unwrap();
    assert_eq!(got.complete, [false]);
    assert!(got.facts.iter().all(|f| f.position != p));
}

/// Counts listings of a `log/` directory and opens, around a [`MemFs`].
#[derive(Debug)]
struct Listings {
    inner: MemFs,
    log_listings: Arc<AtomicU64>,
    opens: Arc<AtomicU64>,
}

impl Fs for Listings {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        if path.ends_with("log") {
            self.log_listings.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<kvik_log::fs::Space> {
        self.inner.space(path)
    }
}

#[test]
fn a_start_after_lists_no_directory_and_opens_few_headers() {
    let fs = written(400);
    let n = segments(&fs);
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let near = whole[whole.len() - 2].last;
    let far = whole[3].last;
    for (k, after) in [near, far].into_iter().enumerate() {
        let (log_listings, opens) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let seam = Listings {
            inner: fs.clone(),
            log_listings: log_listings.clone(),
            opens: opens.clone(),
        };
        let mut r = LogReader::open(ReaderConfig::new(
            "s",
            Arc::new(seam),
            Arc::new(SystemClock::default()),
            Some([1; 16]),
            [20 + k as u8; 16],
        ))
        .unwrap();
        opens.store(0, Ordering::SeqCst);
        log_listings.store(0, Ordering::SeqCst);
        assert!(r.start_after(after).unwrap(), "{after:?}");
        assert_eq!(log_listings.load(Ordering::SeqCst), 0, "after {after:?}");
        let bound = if k == 0 {
            3
        } else {
            3 + 4 * (n.ilog2() as u64 + 1)
        };
        assert!(
            opens.load(Ordering::SeqCst) <= bound,
            "{} opens for {n} segments after {after:?}",
            opens.load(Ordering::SeqCst)
        );
        let want: Vec<ReadBatch> = whole.iter().filter(|b| b.last > after).cloned().collect();
        assert_eq!(batches(&r.refresh().unwrap().events), want);
    }
}

#[test]
fn a_start_past_a_sealed_segment_reads_from_the_next_segment_and_returns_its_last_position() {
    let fs = written(400);
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let f = whole[0].file_id;
    let k = whole
        .iter()
        .position(|b| b.file_id != f)
        .expect("a second segment");
    let generation = whole[0].last.generation;
    let mut r = reader(&fs, 10);
    assert_eq!(
        r.start_past(generation, f).unwrap(),
        Some(whole[k - 1].last)
    );
    let got = batches(&r.refresh().unwrap().events);
    assert_eq!(got, whole[k..]);
}

#[test]
fn a_start_past_is_refused_for_another_generation_and_for_the_marks_own_segment() {
    let fs = written(400);
    let whole = batches(&reader(&fs, 9).refresh().unwrap().events);
    let generation = whole[0].last.generation;
    let newest = whole.last().unwrap().file_id;
    let mut r = reader(&fs, 10);
    assert_eq!(
        r.start_past(generation + 1, whole[0].file_id).unwrap(),
        None
    );
    assert_eq!(r.start_past(generation, newest).unwrap(), None);
    assert_eq!(batches(&r.refresh().unwrap().events), whole);
}
