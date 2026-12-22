//! A store on real files opened again within a boot over an open log segment cut below the durable mark
//! (`spec.md` §3 Recovery rule 2, Q-13588).

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::block_on;
use common::durable::{World, data_lost, gauge, history, num};
use kvik::env::{Fs, OpenMode};
use kvik::{
    LogConfig, LossKind, Position, Reader, ReaderConfig, Reading, SeriesId, Store, StoreConfig,
    Timestamp, Value, View,
};

fn config(dir: &Path, seal: Duration) -> StoreConfig {
    let mut log = LogConfig::default();
    log.segment_size = 16 << 20;
    log.seal_interval = seal;
    StoreConfig::new(dir, "Europe/London")
        .create_if_missing(true)
        .log(log)
}

fn values(r: &Reader, g: SeriesId, from: Timestamp) -> Vec<i64> {
    r.facts(g, from..Timestamp(from.0 + 1_000), View::Current)
        .unwrap()
        .map(|f| f.unwrap().number().unwrap() as i64)
        .collect()
}

/// The open segment that holds batches, and its bytes up to the last that is not zero.
fn written_segment(dir: &Path) -> (PathBuf, u64) {
    let mut found = Vec::new();
    for e in std::fs::read_dir(dir.join("log")).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|e| e == "open") {
            let b = std::fs::read(&p).unwrap();
            let end = b.iter().rposition(|&x| x != 0).map_or(0, |i| i as u64 + 1);
            if end > 64 {
                found.push((p, end));
            }
        }
    }
    assert_eq!(found.len(), 1, "{found:?}");
    found.remove(0)
}

fn await_sealed(open: &Path) {
    let sealed = open.with_extension("kvl");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !sealed.exists() {
        assert!(Instant::now() < deadline, "{sealed:?} is not there");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_store_on_real_files_goes_on_after_its_open_segment_was_cut_below_the_mark() {
    // The first commit after the start rolls the segment, or the seal interval does before any commit.
    for (name, seal) in [("commit", 300_000), ("interval", 100)] {
        let dir = std::env::temp_dir().join(format!("kvik-short-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let long = Duration::from_secs(300);
        let s = block_on(Store::open(config(&dir, long))).unwrap();
        let g = block_on(s.define_series(gauge("a/b/c"))).unwrap();
        let t0 = s.now();
        let emit = |s: &Store, k: i64| -> Position {
            let r = Reading::new(g, Timestamp(t0.0 + k), Value::F64(k as f64));
            let ack = block_on(s.emit(&[r])).unwrap();
            assert_eq!(ack.recorded(), 1);
            ack.first().unwrap()
        };
        let mut at = Vec::new();
        for k in 0..4 {
            at.push(emit(&s, k));
        }
        block_on(s.shutdown()).unwrap();
        drop(s);

        let (p, end) = written_segment(&dir);
        // Inside the last batch's commit block.
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_len(end - 20).unwrap();
        drop(f);

        let s = block_on(Store::open(config(&dir, Duration::from_millis(seal)))).unwrap();
        let lost = |s: &Store| -> Vec<_> {
            s.losses()
                .into_iter()
                .map(|l| (l.kind, l.first, l.last, l.recorded))
                .collect()
        };
        let expected = vec![(LossKind::DataLost, Some(at[3]), Some(at[3]), true)];
        assert_eq!(lost(&s), expected);
        let other = Reader::open(ReaderConfig::new(&dir)).unwrap();
        assert_eq!(values(&s.reader(), g, t0), [0, 1, 2]);
        assert_eq!(values(&other, g, t0), [0, 1, 2]);
        if name == "interval" {
            await_sealed(&p);
        }
        at.push(emit(&s, 4));
        assert!(at[4] > at[3]);
        await_sealed(&p);
        at.push(emit(&s, 5));
        assert_eq!(values(&s.reader(), g, t0), [0, 1, 2, 4, 5]);
        assert_eq!(values(&other, g, t0), [0, 1, 2, 4, 5]);
        assert_eq!(at.iter().collect::<BTreeSet<_>>().len(), at.len());
        block_on(s.shutdown()).unwrap();
        drop(s);

        let s = block_on(Store::open(config(&dir, long))).unwrap();
        assert_eq!(lost(&s), expected);
        assert_eq!(values(&s.reader(), g, t0), [0, 1, 2, 4, 5]);
        block_on(s.shutdown()).unwrap();
        drop((s, other));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn a_store_on_real_files_opens_after_its_open_segment_was_cut_inside_its_header_or_lost_and_takes_readings()
 {
    let base = std::env::temp_dir().join(format!("kvik-short-header-{}", std::process::id()));
    // `None`: the file is gone.
    for cut in (0..64).map(Some).chain([None]) {
        let _ = std::fs::remove_dir_all(&base);
        let long = Duration::from_secs(300);
        let define = |s: &Store| block_on(s.define_series(gauge("a/b/c"))).unwrap();
        let s = block_on(Store::open(config(&base, long))).unwrap();
        let g = define(&s);
        let t0 = s.now();
        let first = block_on(s.emit(&[Reading::new(g, t0, Value::F64(1.0))])).unwrap();
        block_on(s.shutdown()).unwrap();
        drop(s);
        let (p, _) = written_segment(&base);
        match cut {
            Some(len) => {
                let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
                f.set_len(len).unwrap();
            }
            None => std::fs::remove_file(&p).unwrap(),
        }

        let s = block_on(Store::open(config(&base, long))).unwrap();
        let expected = data_lost(&s.losses());
        assert_eq!(s.losses().len(), 1, "{cut:?}");
        assert_eq!(expected.len(), 1, "{cut:?}");
        assert_eq!((expected[0].2, expected[0].3), (first.last(), true));
        // The definition was in the segment too.
        let g = define(&s);
        let other = Reader::open(ReaderConfig::new(&base)).unwrap();
        assert_eq!(values(&other, g, t0), [0; 0], "{cut:?}");
        let ack = block_on(s.emit(&[Reading::new(g, t0, Value::F64(2.0))])).unwrap();
        assert_eq!(ack.recorded(), 1);
        assert!(ack.first() > first.last());
        assert_eq!(values(&s.reader(), g, t0), [2], "{cut:?}");
        assert_eq!(values(&other, g, t0), [2], "{cut:?}");
        block_on(s.shutdown()).unwrap();
        drop((s, other));

        let s = block_on(Store::open(config(&base, long))).unwrap();
        assert_eq!(values(&s.reader(), g, t0), [2], "{cut:?}");
        assert_eq!(data_lost(&s.losses()), expected, "{cut:?}");
        assert_eq!(s.losses().len(), 1, "{cut:?}");
        block_on(s.shutdown()).unwrap();
        drop(s);
    }
    std::fs::remove_dir_all(&base).unwrap();
}

/// A batch of the open segment: where it ends, and its first and last position.
struct Written {
    end: u64,
    first: u64,
    last: u64,
}

/// A store that took a definition and three calls of readings and was shut down: its mark, its open segment and the
/// batches in it, and every acknowledged reading's position and value.
struct Base {
    world: World,
    mark: kvik_log::mark::MarkSlot,
    path: PathBuf,
    image: Vec<u8>,
    batches: Vec<Written>,
    acked: Vec<(u64, f64)>,
}

fn base() -> Base {
    let world = World::new("short");
    let s = world.open();
    let g = block_on(s.define_series(gauge("a/b/c"))).unwrap();
    let mut acked = Vec::new();
    for call in [0..1, 1..3, 3..4] {
        let readings: Vec<_> = call.map(|k| num(g, k, k as f64)).collect();
        let ack = block_on(s.emit(&readings)).unwrap();
        assert_eq!(ack.recorded(), readings.len());
        let first = ack.first().unwrap().sequence;
        acked.extend((first..).zip(&readings).map(|(at, r)| (at, value(r))));
    }
    block_on(s.shutdown()).unwrap();
    drop(s);
    let mark = world.mark();
    let (path, image) = world
        .segments()
        .into_iter()
        .find(|(p, _)| {
            let n = p.file_stem().unwrap().to_str().unwrap();
            n.ends_with(&format!("{:016x}", mark.file_id))
        })
        .unwrap();
    let id = kvik_log::batch::SegmentIdentity {
        store_id: mark.store_id,
        file_id: mark.file_id,
        generation: mark.generation,
    };
    let scanned = kvik_log::scan::scan(&image, &id, kvik_log::scan::ScanLimit::End).unwrap();
    let batches: Vec<_> = scanned
        .batches
        .iter()
        .map(|b| Written {
            end: b.end(),
            first: b.commit.first_sequence,
            last: b.commit.last_sequence,
        })
        .collect();
    assert!(batches.len() >= 4);
    assert_eq!(batches[0].first, 1);
    assert_eq!(batches.last().unwrap().end, mark.offset);
    Base {
        world,
        mark,
        path,
        image,
        batches,
        acked,
    }
}

fn value(r: &Reading) -> f64 {
    match r.value {
        Value::F64(v) => v,
        _ => unreachable!("only numbers are written"),
    }
}

fn held(r: &Reader, g: SeriesId) -> Vec<(u64, f64)> {
    let facts = history(r, g);
    let mut v: Vec<_> = facts
        .iter()
        .map(|f| (f.position.sequence, f.number().unwrap()))
        .collect();
    v.sort_by_key(|x| x.0);
    v
}

/// The base store opened with its open segment `cut` bytes long, or with the file gone.
fn open_cut_at(b: &Base, cut: Option<u64>, new_boot: bool) {
    let at_case = format!("cut {cut:?}, new boot {new_boot}");
    let mut w = World::new("short");
    w.fs = Arc::new(b.world.fs.snapshot());
    match cut {
        Some(len) => {
            let f = w.fs.open(&b.path, OpenMode::ReadWrite).unwrap();
            f.set_len(len).unwrap();
            f.sync_all().unwrap();
        }
        None => w.fs.remove_file(&b.path).unwrap(),
    }
    if new_boot {
        w.boot.set(Some([2; 16]));
    }
    let len = cut.unwrap_or(0);
    let last_kept = b.batches.iter().rfind(|x| x.end <= len);
    let last_kept = last_kept.map_or(0, |x| x.last);
    let kept: Vec<_> = b
        .acked
        .iter()
        .filter(|a| a.0 <= last_kept)
        .copied()
        .collect();
    let position = |sequence| Position {
        generation: b.mark.generation,
        sequence,
    };
    let lost: Vec<_> = (last_kept < b.mark.last_sequence)
        .then(|| {
            let (first, last) = (position(last_kept + 1), position(b.mark.last_sequence));
            (first, Some(first), Some(last), true)
        })
        .into_iter()
        .collect();

    let s = block_on(Store::open(w.config())).unwrap_or_else(|e| panic!("{at_case}: {e:?}"));
    assert_eq!(data_lost(&s.losses()), lost, "{at_case}");
    assert_eq!(s.losses().len(), lost.len(), "{at_case}");
    let g = block_on(s.define_series(gauge("a/b/c"))).unwrap();
    // Until the first commit a reader of the same boot returns a batch that lost only zero bytes (Q-13591).
    let zeros_lost = b.batches.iter().find(|x| x.end > len).filter(|x| {
        !new_boot
            && cut.is_some()
            && b.image[len as usize..x.end as usize]
                .iter()
                .all(|&x| x == 0)
    });
    let seen = zeros_lost.map_or(last_kept, |x| x.last);
    let before: Vec<_> = b.acked.iter().filter(|a| a.0 <= seen).copied().collect();
    assert_eq!(held(&s.reader(), g), before, "{at_case}");
    let ack = block_on(s.emit(&[num(g, 10, 10.0)])).unwrap();
    assert_eq!(ack.recorded(), 1, "{at_case}");
    let new = ack.first().unwrap().sequence;
    assert!(new > b.mark.last_sequence, "{at_case}");
    let mut expected = kept;
    expected.push((new, 10.0));
    // When that batch holds the definition, the store takes the series as defined and readers do not (Q-13594).
    let readable = zeros_lost.is_none_or(|x| x.first > 1);
    if readable {
        assert_eq!(held(&s.reader(), g), expected, "{at_case}");
        assert_eq!(held(&w.reader(), g), expected, "{at_case}");
    }
    block_on(s.shutdown()).unwrap();
    drop(s);

    let s = w.open();
    assert_eq!(data_lost(&s.losses()), lost, "{at_case}");
    assert_eq!(s.losses().len(), lost.len(), "{at_case}");
    if readable {
        assert_eq!(held(&s.reader(), g), expected, "{at_case}");
    }
    block_on(s.shutdown()).unwrap();
}

/// The lengths in `part` of the two halves of zero to 64 bytes past the mark.
fn open_at_lengths(part: usize, new_boot: bool) {
    let b = base();
    let half = b.mark.offset / 2;
    let lengths = [0..half, half..b.mark.offset + 65][part].clone();
    for cut in lengths {
        open_cut_at(&b, Some(cut), new_boot);
    }
}

#[test]
fn a_store_opens_at_every_length_of_its_open_segment_up_to_half_the_mark_on_the_same_boot() {
    open_at_lengths(0, false);
}

#[test]
fn a_store_opens_at_every_length_of_its_open_segment_from_half_the_mark_to_past_it_on_the_same_boot()
 {
    open_at_lengths(1, false);
}

#[test]
fn a_store_opens_at_every_length_of_its_open_segment_up_to_half_the_mark_on_a_new_boot() {
    open_at_lengths(0, true);
}

#[test]
fn a_store_opens_at_every_length_of_its_open_segment_from_half_the_mark_to_past_it_on_a_new_boot() {
    open_at_lengths(1, true);
}

#[test]
fn a_store_opens_without_its_open_segment_on_the_same_and_a_new_boot() {
    let b = base();
    for new_boot in [false, true] {
        open_cut_at(&b, None, new_boot);
    }
}
