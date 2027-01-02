//! A read of the log placed at its first position by [`kvik_log::reader::LogReader::start_from`].

use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;

use kvik_log::fs::{Fs, OpenMode};
use kvik_log::manifest::{LossCause, LostRange, RECORD_LOST_RANGE, encode_record, read_manifest};
use kvik_log::reader::{LogReader, ReadBatch};
use kvik_log::store::read_descriptor;

use super::*;
use crate::durable::compact::job::counting::{Bytes, Counting};
use crate::durable::deliver::{before, next};
use crate::durable::restore::open_tests::{Rig, emit, gauge, shut};

const DIR: &str = "placed";

fn reader(r: &Rig) -> LogReader {
    crate::durable::start::log_reader(Path::new(DIR), &r.env()).unwrap()
}

/// A closed store of 30 facts of one series over at least three sealed segments, and its batches.
fn written() -> (Rig, Vec<ReadBatch>) {
    let r = Rig::new();
    let s = r.open(DIR).unwrap();
    let id = kvik_backup::fake::block_on(s.define_series(gauge("a/b/one"))).unwrap();
    for k in 0..30 {
        emit(&s, id, k, 0.0);
        if (k + 1) % 10 == 0 {
            r.seal(&s, DIR);
        }
    }
    shut(s);
    let mut log = reader(&r);
    let events = log.refresh().unwrap().events;
    log.close().unwrap();
    let batches = events.into_iter().filter_map(|e| match e {
        ReadEvent::Batch(b) => Some(b),
        _ => None,
    });
    (r, batches.collect())
}

/// The positions read from `at` to the log's end with every position compacted, and the regions met.
fn read(r: &Rig, at: LogPos, to: LogPos) -> (Result<Vec<LogPos>, Unread>, usize) {
    let mut log = reader(r);
    let placed = log.start_from(before(at)).unwrap();
    assert!(placed, "a kept segment reaches down to {at:?}");
    let mut regions = 0;
    let chunks = Chunks::of_ranges(&[(at.generation, u64::MAX)], &[], &[]);
    let got = read_positions(
        &mut log,
        (at, to),
        placed,
        (&chunks, &Latch::default()),
        &mut |_, _, _| regions += 1,
    );
    log.close().unwrap();
    let positions = got.map(|(s, _)| s.facts.iter().map(|f| f.position).collect());
    (positions, regions)
}

fn damage(r: &Rig, b: &ReadBatch) {
    let path = Path::new(DIR)
        .join(kvik_log::store::LOG_DIR)
        .join(format!("{:08x}-{:016x}.kvl", b.first.generation, b.file_id));
    r.fs.poke(&path, b.offset as usize + 40, &[0xff; 8]);
}

/// Q-4402: damage hides the position from the read; its segment is still kept, so the consumer goes on past it.
#[test]
fn a_placed_read_over_damage_at_its_position_is_not_behind_the_log() {
    let (r, batches) = written();
    let last = batches.last().unwrap();
    // The seal timer may end a segment after any batch: one of three or more, and not the lowest.
    let of = |k: usize| batches.get(k).map(|b| b.file_id);
    let first = (1..batches.len())
        .find(|&k| of(k - 1) != of(k) && of(k) == of(k + 2))
        .unwrap();
    // The first batch of a segment, so that nothing at or below the position is returned, and one inside it.
    for k in [first, first + 1] {
        let b = &batches[k];
        damage(&r, b);
        let want: Vec<LogPos> = batches[k + 1..].iter().map(|b| b.first).collect();
        let (got, regions) = read(&r, b.first, next(last.last));
        assert_eq!(got.unwrap(), want);
        assert_eq!(regions, 1);
    }
}

/// Nothing in the segment says how far its damaged end reached: a hole, whose position compacted files hold.
#[test]
fn a_placed_read_at_a_segments_last_batch_is_behind_the_log_once_that_is_damaged() {
    let (r, batches) = written();
    let last = batches.last().unwrap();
    let ends = batches
        .windows(2)
        .find(|w| w[0].file_id != w[1].file_id)
        .unwrap();
    damage(&r, &ends[0]);
    let (got, regions) = read(&r, ends[0].first, next(last.last));
    assert!(matches!(got, Err(Unread::Below)), "{got:?}");
    assert_eq!(regions, 1);
}

#[test]
fn a_placed_read_returns_exactly_the_facts_of_its_span() {
    let (r, batches) = written();
    for (i, a) in batches.iter().enumerate() {
        for z in &batches[i..] {
            let want: Vec<LogPos> = batches
                .iter()
                .filter(|b| b.first >= a.first && b.first < z.first)
                .filter(|b| matches!(b.content.items[0], Item::Fact(_)))
                .map(|b| b.first)
                .collect();
            assert_eq!(read(&r, a.first, z.first).0.unwrap(), want);
        }
    }
}

/// An unplaced read passes over the whole log below its span, so parts the size of the span would refresh once a batch.
#[test]
fn an_unplaced_read_of_one_position_reads_no_more_than_one_of_the_whole_log() {
    let (r, batches) = written();
    let bytes = Arc::new(Bytes::default());
    let mut env = r.env();
    env.fs = Arc::new(Counting {
        inner: env.fs.clone(),
        bytes: bytes.clone(),
    });
    let read = |at: LogPos, to: LogPos| {
        let mut log = crate::durable::start::log_reader(Path::new(DIR), &env).unwrap();
        let from = bytes.read.load(Relaxed);
        let got = read_positions(
            &mut log,
            (at, to),
            false,
            (&Chunks::default(), &Latch::default()),
            &mut |_, _, _| {},
        );
        let read = bytes.read.load(Relaxed) - from;
        log.close().unwrap();
        (got.unwrap().0.facts.len(), read)
    };
    let last = batches
        .iter()
        .rfind(|b| matches!(b.content.items[0], Item::Fact(_)))
        .unwrap();
    let (all, whole) = read(batches[0].first, next(last.last));
    let (one, short) = read(last.first, next(last.first));
    assert_eq!((all, one), (30, 1));
    assert!(short <= whole, "{short} bytes, {whole} for the whole log");
}

/// Records `first..=last` lost in the manifest of a closed store, whose id it gives.
fn record_lost(r: &Rig, (first, last): (LogPos, LogPos)) -> [u8; 16] {
    let id = read_descriptor(&r.fs, Path::new(DIR)).unwrap().store_id;
    let path = Path::new(DIR).join(kvik_log::store::MANIFEST);
    let bytes = r.fs.read(&path).unwrap();
    let epoch = read_manifest(&bytes, &id).unwrap().last_epoch() + 1;
    let at = |p: LogPos| (p.generation, p.sequence);
    let range = LostRange {
        positions: None,
        identity: at(first),
        first: at(first),
        last: at(last),
        file_id: 9,
        offset: 0,
        length: 0,
        cause: LossCause::Unknown,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    };
    let f = r.fs.open(&path, OpenMode::ReadWrite).unwrap();
    let record = encode_record(RECORD_LOST_RANGE, epoch, first.generation, 1, Some(&range));
    f.write_at(&record, f.len().unwrap()).unwrap();
    f.sync_all().unwrap();
    id
}

/// Nothing above a hole at the log's end names it: a loss recorded further on does not carry the read past it.
#[test]
fn a_read_ends_at_a_hole_without_a_record_below_a_loss_not_told_of_yet() {
    for lost in [1, 5] {
        let (r, batches) = written();
        let end = batches.last().unwrap().last;
        let up = |n| LogPos {
            sequence: end.sequence + n,
            ..end
        };
        let id = record_lost(&r, (up(lost), up(7)));
        let span = read_facts(
            (Path::new(DIR), &r.env(), &id),
            (batches[0].first, up(9)),
            (&Latch::default(), 0),
            &mut |_, _, _| {},
            &mut |_| unreachable!("no versioned fact"),
        );
        assert_eq!(span.unwrap().until, Some(up(1)), "{lost}");
    }
}
