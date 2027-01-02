//! A store whose ids skip more names than a pass looks for (Q-13159): a run of creations the disk refused leaves one.

use super::continuity::record_released;
use super::parts_and_lookup::{fact, names, reader, store};
use super::spans_lookup::replaced::drop_last_of;
use super::spans_lookup::{Seen, Watching};
use super::*;
use crate::name::SegmentName;
use crate::reader::segments::{MAX_PROBES, MAX_SEARCH};
use crate::reader::{Wanted, WantedAt, Within};
use crate::store::{LOG_DIR, StoreDir};
use crate::writer::{Log, LogWriter, SystemClock, WriterConfig};

const GAP: u64 = MAX_PROBES + 1;

struct Far {
    fs: Arc<MemFs>,
    /// The last segment below the gap and the first above it.
    below: SegmentName,
    above: SegmentName,
}

fn put_in(log: &Log, calls: std::ops::Range<i64>) {
    for k in calls {
        let items = (0..20).map(|i| fact(i, k, k as u64)).collect();
        log.submit(items).unwrap().wait().unwrap();
    }
}

fn restarted(fs: &Arc<MemFs>) -> Log {
    let store = StoreDir::open(fs.clone(), Path::new("s"), None).unwrap();
    let cfg = WriterConfig {
        segment_size: 16 << 10,
        max_batch_bytes: 4 << 10,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        ..WriterConfig::default()
    };
    let w = LogWriter::open(store, cfg, Some([2; 16]), Duration::ZERO, 0).unwrap();
    Log::start(w, Arc::new(SystemClock::default())).unwrap()
}

/// A log of three stretches of 60 calls, `GAP` ids unused between the first and the second.
fn far() -> Far {
    far_by(GAP)
}

/// [`far`] with `gap` ids unused.
fn far_by(gap: u64) -> Far {
    let (fs, log) = store(60);
    log.shutdown().unwrap();
    let (below, log) = gap_of(&fs, gap);
    put_in(&log, 60..180);
    log.shutdown().unwrap();
    let all = names(&fs);
    let above = *all.iter().find(|n| n.file_id > below.file_id).unwrap();
    assert!(above.file_id > below.file_id + gap, "{all:?}");
    Far { fs, below, above }
}

/// Starts the log of `fs` again `GAP` ids past its last segment, which it returns too.
fn gap_after(fs: &Arc<MemFs>) -> (SegmentName, Log) {
    gap_of(fs, GAP)
}

fn gap_of(fs: &Arc<MemFs>, gap: u64) -> (SegmentName, Log) {
    let below = *names(fs).last().unwrap();
    // What a creation cut short leaves: the next start removes it, and its id is spent.
    let burnt = SegmentName {
        file_id: below.file_id + gap,
        sealed: false,
        ..below
    };
    let path = Path::new("s").join(LOG_DIR).join(burnt.to_string());
    fs.open(&path, crate::fs::OpenMode::CreateNew).unwrap();
    (below, restarted(fs))
}

fn facts_of(events: &[ReadEvent]) -> usize {
    events
        .iter()
        .map(|e| match e {
            ReadEvent::Batch(b) => b.content.items.len(),
            e => panic!("{e:?}"),
        })
        .sum()
}

mod jump;

/// The facts of the whole log: 180 calls of 20, and the 12 revisions of [`store`].
const ALL: usize = 180 * 20 + 12;

#[test]
fn a_store_with_a_far_gap_is_read_whole_and_looked_up() {
    let f = far();
    let mut r = reader(&f.fs, 70);
    assert_eq!(facts_of(&r.refresh().unwrap().events), ALL);
    let wanted: Vec<Wanted> = (0..20)
        .map(|series_id| Wanted {
            series_id,
            from: i64::MIN,
            to: i64::MAX,
        })
        .collect();
    let got = r
        .lookup_within(&wanted, &|_, _, _| false, Within::default())
        .unwrap();
    assert!(got.complete.iter().all(|c| *c));
    assert_eq!(got.facts.len(), ALL);
    let at = r.position_at(i64::MAX, &|_, _, _| false).unwrap();
    let through = Some(r.state().durable);
    assert!(at.complete);
    assert_eq!(at.position, through);
}

#[test]
fn a_reader_stopped_below_a_far_gap_goes_on_over_it() {
    let f = far();
    let mut r = reader(&f.fs, 72);
    let mut read = 0;
    while r.view.file_id < f.below.file_id {
        read += facts_of(&r.refresh_some(1).unwrap().0.events);
    }
    read += facts_of(&r.refresh().unwrap().events);
    assert_eq!(read, ALL);
}

#[test]
fn a_reader_starts_at_every_position_on_each_side_of_a_far_gap() {
    let f = far();
    let mut starts = Vec::new();
    for e in reader(&f.fs, 73).refresh().unwrap().events {
        if let ReadEvent::Batch(b) = e {
            starts.push(b.first);
        }
    }
    let total = starts.len();
    let lens: Vec<_> =
        f.fs.read_dir(&Path::new("s").join(LOG_DIR))
            .unwrap()
            .into_iter()
            .filter_map(|e| Some((SegmentName::parse(&e.name)?, e.len)))
            .collect();
    for (k, first) in starts.iter().enumerate().step_by(7) {
        let mut r = reader(&f.fs, 74);
        let after = Position {
            sequence: first.sequence - 1,
            ..*first
        };
        assert!(k == 0 || r.start_after(after).unwrap(), "{first:?}");
        if k > 0 {
            let ahead = lens
                .iter()
                .filter(|(n, _)| n.sealed && n.file_id >= r.view.file_id)
                .map(|(_, len)| len)
                .sum::<u64>();
            assert_eq!(r.sealed_bytes_ahead().unwrap(), ahead);
        }
        assert_eq!(r.refresh().unwrap().events.len(), total - k, "{first:?}");
    }
}

#[test]
fn a_reader_starts_past_a_segment_followed_by_a_far_gap() {
    let f = far();
    let mut r = reader(&f.fs, 75);
    let n = f.below;
    let after = r.start_past(n.generation, n.file_id).unwrap();
    assert!(after.is_some());
    assert_eq!(r.view.file_id, f.above.file_id);
    assert!(!r.refresh().unwrap().events.is_empty());
}

#[test]
fn a_segment_a_listing_misses_is_found_by_the_one_taken_again() {
    let f = far();
    let all = names(&f.fs);
    let r = reader(&f.fs, 76);
    let mark = r.read_mark().unwrap();
    let mut listed = all.clone();
    listed.retain(|n| n.file_id != all[1].file_id && n.file_id <= mark.file_id);
    r.fill(&mut listed, &mark).unwrap();
    assert!(listed.contains(&all[1]));
    assert!(listed.is_sorted_by_key(|n| n.file_id));
}

#[test]
fn a_listed_segment_gone_beside_a_far_gap_is_still_missing() {
    let f = far();
    let all = names(&f.fs);
    let gone = all[1];
    f.fs.remove_file(&Path::new("s").join(LOG_DIR).join(gone.to_string()))
        .unwrap();
    let got = reader(&f.fs, 77).refresh();
    match got {
        Err(ReaderError::SegmentMissing { file_id }) => assert_eq!(file_id, gone.file_id),
        Ok(u) => assert!(
            u.events.iter().any(|e| matches!(e, ReadEvent::Hole { .. })),
            "never silent"
        ),
        Err(e) => panic!("{e:?}"),
    }
}

#[test]
fn a_summary_from_below_a_far_gap_goes_on_over_it_without_looking_for_each_name() {
    let (fs, log) = store(60);
    log.shutdown().unwrap();
    let seen = Arc::new(Seen::default());
    let watching = Arc::new(Watching {
        inner: fs.clone(),
        seen: seen.clone(),
    });
    let clock = Arc::new(SystemClock::default());
    let mut r = LogReader::open(ReaderConfig::new(
        "s",
        watching,
        clock,
        Some([2; 16]),
        [78; 16],
    ))
    .unwrap();
    let wanted = [Wanted {
        series_id: 4,
        from: i64::MIN,
        to: i64::MAX,
    }];
    let mut look = |calls: usize| {
        r.refresh().unwrap();
        seen.take();
        let got = r.lookup(&wanted, &|_, _, _| false).unwrap();
        assert!(got.complete[0]);
        assert_eq!(got.facts.len(), calls);
        assert_eq!(got.vanished, 0, "the summary is not built again");
        seen.take().0
    };
    look(60);
    let (_, log) = gap_after(&fs);
    // The segment above the gap is open at the first two, then sealed with others after it.
    for (calls, facts) in [(60..61, 61), (61..62, 62), (62..180, 180), (180..181, 181)] {
        put_in(&log, calls);
        let opens = look(facts);
        assert!(opens < 100, "{facts} calls: {opens} opens");
    }
    log.shutdown().unwrap();
}

/// Only a search that meets more absent names than the limit lists the directory, and once a call.
#[test]
fn a_lookup_at_positions_takes_no_listing_unless_too_many_names_are_absent() {
    for (gap, lists) in [(MAX_SEARCH / 2, false), (GAP, true)] {
        lookup_at_on_each_side(gap, lists);
    }
}

fn lookup_at_on_each_side(gap: u64, lists: bool) {
    let f = far_by(gap);
    let mut above = Vec::new();
    let mut below = Vec::new();
    for e in reader(&f.fs, 78).refresh().unwrap().events {
        if let ReadEvent::Batch(b) = e {
            let to = if above.is_empty() && b.first.sequence <= 60 * 20 {
                &mut below
            } else {
                &mut above
            };
            let Item::Fact(i) = &b.content.items[0] else {
                panic!("{b:?}")
            };
            to.push(WantedAt {
                series_id: i.series_id,
                t: i.t,
                position: b.first,
            });
        }
    }
    let (mut r, seen) = jump::watched(Path::new("s"), f.fs.clone());
    // Among the three newest segments, which are tried first.
    assert!(r.start_after(above[above.len() - 10].position).unwrap());
    assert_eq!(seen.take().2, 0);
    if lists {
        let kind = std::io::ErrorKind::Other;
        f.fs.fail_nth(crate::fs::FaultOp::ReadDir, LOG_DIR, 0, kind);
        assert!(r.lookup_at(&below[..1], &|_, _, _| false).is_err());
        seen.take();
    }
    for side in [&below, &above] {
        let got = r.lookup_at(side, &|_, _, _| false).unwrap();
        assert_eq!(seen.take().2, if lists { 2 } else { 0 });
        assert!(got.complete.iter().all(|c| *c));
        assert_eq!(got.facts.len(), side.len());
    }
}

/// Past a far gap no name is looked for but those listed, so one that left is judged only if the reader asks for it: a
/// fact was taken from it, or the manifest names it released.
#[test]
fn a_segment_that_left_past_a_far_gap_is_judged_by_a_summary_from_below_it() {
    let wanted = |series_id| {
        [Wanted {
            series_id,
            from: i64::MIN,
            to: i64::MAX,
        }]
    };
    for (took, released) in [(true, false), (false, true), (false, false)] {
        let (fs, log) = store(60);
        log.shutdown().unwrap();
        let mut r = reader(&fs, 79);
        assert!(r.lookup(&wanted(4), &|_, _, _| false).unwrap().complete[0]);
        let (below, log) = gap_after(&fs);
        let mut next = 60;
        while r.read_mark().unwrap().file_id <= below.file_id {
            put_in(&log, next..next + 1);
            next += 1;
        }
        r.refresh().unwrap();
        r.lookup(&wanted(if took { 4 } else { 99 }), &|_, _, _| false)
            .unwrap();
        put_in(&log, next..180);
        log.shutdown().unwrap();
        let all = names(&fs);
        let gone = *all.iter().find(|n| n.file_id > below.file_id).unwrap();
        assert!(gone.sealed);
        if released {
            record_released(&fs, &[gone]);
        }
        fs.remove_file(&Path::new("s").join(LOG_DIR).join(gone.to_string()))
            .unwrap();
        // Recorded losses cover every gap, so that only the segment itself counts.
        let got = r.lookup(&wanted(4), &|_, _, _| true);
        match got {
            Err(ReaderError::Released { .. }) => assert!(released, "{took}"),
            Ok(l) => assert_eq!((released, l.complete[0]), (false, !took)),
            Err(e) => panic!("{took} {released}: {e:?}"),
        }
    }
}

fn path(n: SegmentName) -> std::path::PathBuf {
    Path::new("s").join(LOG_DIR).join(n.to_string())
}

/// `n`, open or sealed since, under its name now.
fn now(fs: &MemFs, n: SegmentName) -> SegmentName {
    *names(fs).iter().find(|x| x.file_id == n.file_id).unwrap()
}

/// A reader of `fs` that counts the names it opens.
fn counting(fs: &Arc<MemFs>, id: u8) -> (LogReader, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let watching = Arc::new(Watching {
        inner: fs.clone(),
        seen: seen.clone(),
    });
    let clock = Arc::new(SystemClock::default());
    let cfg = ReaderConfig::new("s", watching, clock, Some([2; 16]), [id; 16]);
    (LogReader::open(cfg).unwrap(), seen)
}

/// Whether a lookup of the whole of series 4 is complete, and how many facts it finds.
fn series_4(r: &mut LogReader) -> (bool, usize) {
    let all = [Wanted {
        series_id: 4,
        from: i64::MIN,
        to: i64::MAX,
    }];
    let got = r.lookup(&all, &|_, _, _| false).unwrap();
    (got.complete[0], got.facts.len())
}

/// Each name looked for is opened under two names.
const NAMES: u64 = 2 * MAX_PROBES;

/// Above its last batch the segment below the gap does not read, or the one above the gap nowhere.
#[test]
fn damage_beside_a_far_gap_is_judged_without_looking_for_each_name() {
    for above_gap in [false, true] {
        let (fs, log) = store(60);
        log.shutdown().unwrap();
        let last = *names(&fs).last().unwrap();
        let burnt = SegmentName {
            file_id: last.file_id + 4 * GAP,
            sealed: false,
            ..last
        };
        fs.open(&path(burnt), crate::fs::OpenMode::CreateNew)
            .unwrap();
        let log = restarted(&fs);
        put_in(&log, 60..180);
        log.shutdown().unwrap();
        let all = names(&fs);
        let next = all.iter().position(|n| n.file_id > last.file_id).unwrap();
        let of = all[if above_gap { next } else { next - 1 }];
        let len = fs.read(&path(of)).unwrap().len();
        let cut = if above_gap { len } else { 6_000 };
        fs.poke(&path(of), len - cut, &vec![0xff; cut]);

        let (mut r, seen) = counting(&fs, 80);
        let u = r.refresh().unwrap();
        let lost = |e: &&ReadEvent| matches!(e, ReadEvent::Corruption { .. });
        assert_eq!(u.events.iter().filter(lost).count(), 1, "{above_gap}");
        let (opens, _, _) = seen.take();
        assert!(opens < NAMES + 200, "{above_gap}: {opens} opens to read on");
        let mut first = None;
        for k in 0..3 {
            let got = series_4(&mut r);
            assert!(!got.0);
            assert_eq!(*first.get_or_insert(got), got);
            let (opens, _, _) = seen.take();
            let bound = if k == 0 { NAMES } else { 0 } + 200;
            assert!(opens < bound, "{above_gap}: {opens} opens at lookup {k}");
        }
        assert_eq!(first, Some(series_4(&mut reader(&fs, 81))));
    }
}

/// Absent, it and the gap above it are one run of names, which a reader does not look for again one by one.
#[test]
fn a_segment_put_back_between_a_damaged_one_and_a_far_gap_is_found_by_a_reader_that_missed_it() {
    for gap in [2 * MAX_SEARCH, GAP] {
        let f = far_by(gap);
        let below = now(&f.fs, f.below);
        let all = names(&f.fs);
        let damaged = path(all[all.iter().position(|n| *n == below).unwrap() - 1]);
        let len = f.fs.read(&damaged).unwrap().len();
        f.fs.poke(&damaged, len - 4, &[0xff; 4]);
        let (mut r, seen) = counting(&f.fs, 82);
        let whole = series_4(&mut r);
        assert!(whole.0);
        let bytes = f.fs.read(&path(below)).unwrap();
        f.fs.remove_file(&path(below)).unwrap();
        for _ in 0..2 {
            assert!(!series_4(&mut r).0);
        }
        assert!(r.gone.holds(below.generation, below.file_id));
        seen.take();
        assert!(!series_4(&mut r).0);
        let (opens, _, _) = seen.take();
        assert!(opens < 200, "{opens} opens");
        let back = f.fs.open(&path(below), crate::fs::OpenMode::CreateNew);
        back.unwrap().write_at(&bytes, 0).unwrap();
        assert_eq!(series_4(&mut r), whole);
        assert_eq!(series_4(&mut reader(&f.fs, 83)), whole);
    }
}

#[test]
fn the_new_end_of_a_segment_replaced_below_a_far_gap_is_judged_without_looking_for_each_name() {
    let f = far();
    let (mut r, seen) = counting(&f.fs, 84);
    r.probe_limit = 64;
    let whole = series_4(&mut r);
    assert!(whole.0);
    let below = now(&f.fs, f.below);
    drop_last_of(&f.fs, &path(below), below);
    seen.take();
    let got = series_4(&mut r);
    assert!(!got.0 && got.1 < whole.1, "{got:?}");
    let (opens, _, _) = seen.take();
    assert!(opens < 400, "{opens} opens");
}
