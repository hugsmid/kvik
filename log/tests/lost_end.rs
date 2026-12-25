//! What a log says is lost at the end of a segment (`spec.md` §3 Recovery rule 2): only the mark's segment can have a
//! torn tail, and bytes its file does not hold complete no batch.

#[path = "lost_end/damaged_again.rs"]
mod damaged_again;
#[allow(dead_code)]
mod short_rig;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use kvik_log::content::Item;
use kvik_log::facts::Value;
use kvik_log::fs::{DirEntry, Fs, FsFile, MemFs, OpenMode, Space};
use kvik_log::reader::{LogReader, Lookup, ReadEvent, ReaderConfig, TAIL, Wanted, WantedAt};
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::writer::Position;
use proptest::prelude::*;

use short_rig::*;

/// A region's segment and byte span.
type Span = (u64, u64, u64);

/// What a reader said so far, by position.
#[derive(Clone, Default, PartialEq)]
struct Seen {
    read: BTreeMap<u64, Item>,
    lost: Vec<(u64, u64)>,
    holes: Vec<(u64, u64)>,
    spans: Vec<Span>,
}

impl std::fmt::Debug for Seen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let read: Vec<_> = self.read.keys().collect();
        let (lost, holes, spans) = (&self.lost, &self.holes, &self.spans);
        write!(
            f,
            "read {read:?} lost {lost:?} holes {holes:?} in {spans:?}"
        )
    }
}

impl Seen {
    fn take(&mut self, events: &[ReadEvent], mark: u64) {
        for (k, e) in events.iter().enumerate() {
            match e {
                ReadEvent::Batch(b) if b.recovery().is_none() => {
                    self.read.extend(by_position([&b.content]));
                }
                ReadEvent::Batch(_) => {}
                ReadEvent::Void { above, .. } => self.read.retain(|&p, _| p <= above.sequence),
                ReadEvent::Hole { first, last, .. } => {
                    self.holes.push((first.sequence, last.sequence));
                }
                ReadEvent::Corruption {
                    file_id,
                    region,
                    through,
                    earlier,
                    ..
                } => {
                    assert!(!earlier);
                    let named = self.lost.iter().map(|l| l.1).max();
                    let read = self.read.keys().next_back().copied();
                    let before = region.last_sequence_before.or(named.max(read)).unwrap_or(0);
                    // One with no end given ends before the next batch read, or at the mark (Q-938).
                    let next = events[k..].iter().find_map(|e| match e {
                        ReadEvent::Batch(b) => Some(b.first.sequence),
                        _ => None,
                    });
                    let last = region
                        .first_sequence_after
                        .map(|s| s - 1)
                        .or(*through)
                        .or(next.map(|s| s - 1))
                        .unwrap_or(mark);
                    if last > before {
                        self.lost.push((before + 1, last));
                    }
                    self.spans.push((*file_id, region.start, region.end));
                }
            }
        }
    }

    fn refresh(&mut self, r: &mut LogReader, mark: u64) {
        let u = r.refresh().unwrap();
        assert!(!u.discarded);
        self.take(&u.events, mark);
    }

    /// Every position said to be lost or missing.
    fn named(&self) -> BTreeSet<u64> {
        let ranges = self.lost.iter().chain(&self.holes);
        ranges.flat_map(|&(a, z)| a..=z).collect()
    }
}

/// What a new reader says.
fn new_reader(r: &mut Rig) -> Seen {
    let mark = r.mark().last_sequence;
    let mut s = Seen::default();
    s.refresh(&mut r.reader(), mark);
    s
}

fn every() -> Vec<Wanted> {
    (1..=3)
        .map(|series_id| Wanted {
            series_id,
            from: i64::MIN,
            to: i64::MAX,
        })
        .collect()
}

fn holds(lost: &[Span], f: u64, a: u64, z: u64) -> bool {
    z != TAIL && lost.iter().any(|l| l.0 == f && l.1 <= a && z <= l.2)
}

fn facts_of(l: &Lookup) -> BTreeMap<u64, Item> {
    l.facts
        .iter()
        .map(|f| (f.position.sequence, Item::Fact(f.row.clone())))
        .collect()
}

/// The facts a lookup of everything finds with `lost` taken as lost, and whether it is complete.
fn look_up(r: &mut LogReader, lost: &[Span]) -> (BTreeMap<u64, Item>, bool) {
    let l = r.lookup(&every(), &|f, a, z| holds(lost, f, a, z)).unwrap();
    (facts_of(&l), l.complete.iter().all(|&c| c))
}

/// The positions [`LogReader::lookup_at`] is complete for, among `acked`.
fn look_up_at(
    r: &mut LogReader,
    acked: &BTreeMap<u64, Item>,
    lost: &[Span],
) -> (BTreeMap<u64, Item>, BTreeSet<u64>) {
    let wanted: Vec<WantedAt> = acked
        .iter()
        .map(|(&sequence, item)| {
            let Item::Fact(row) = item else {
                panic!("{item:?}")
            };
            WantedAt {
                series_id: row.series_id,
                t: row.t,
                position: Position {
                    generation: 0,
                    sequence,
                },
            }
        })
        .collect();
    let l = r
        .lookup_at(&wanted, &|f, a, z| holds(lost, f, a, z))
        .unwrap();
    let complete = wanted.iter().zip(&l.complete).filter(|(_, c)| **c);
    let complete = complete.map(|(w, _)| w.position.sequence).collect();
    (facts_of(&l), complete)
}

fn without(items: &BTreeMap<u64, Item>, (a, z): (u64, u64)) -> BTreeMap<u64, Item> {
    let mut left = items.clone();
    left.retain(|p, _| !(a..=z).contains(p));
    left
}

#[derive(Clone, Copy, Debug)]
enum Fill {
    Ones,
    Zeros,
    Cut,
}
const FILLS: [Fill; 3] = [Fill::Ones, Fill::Zeros, Fill::Cut];

/// Damages segment `file_id` from byte `from`: to its end, or up to `to`.
fn damage(r: &Rig, file_id: u64, (from, to): (u64, u64), fill: Fill) {
    let (_, p) = r.segment(file_id);
    let len = r.fs.read(&p).unwrap().len() as u64;
    let bytes = (to.min(len) - from.min(len)) as usize;
    match fill {
        Fill::Ones => r.fs.poke(&p, from as usize, &vec![0xff; bytes]),
        Fill::Zeros => r.fs.poke(&p, from as usize, &vec![0; bytes]),
        Fill::Cut => r.cut(&p, from.min(len)),
    }
}

fn layout(r: &Rig, file_id: u64) -> Vec<Held> {
    let (n, p) = r.segment(file_id);
    batches_of(&r.fs.read(&p).unwrap(), &n)
}

/// Positions 1 to 9 in segment 1, which awaits its seal, and 10 and 11 in segment 2, the mark's.
fn awaiting() -> Rig {
    let mut r = Rig::new();
    r.open();
    for n in [3, 2, 4] {
        r.write_facts(n);
    }
    r.pass_seal_interval();
    r.write_facts(2);
    assert_eq!(r.mark().file_id, 2);
    assert!(!r.segment(1).0.sealed);
    r
}

/// [`awaiting`] with the last batch of segment 1, positions 6 to 9, damaged from 8 bytes past its start.
fn damaged(fill: Fill) -> (Rig, Held) {
    let r = awaiting();
    let last = layout(&r, 1).pop().unwrap();
    damage(&r, 1, (last.offset + 8, last.end), fill);
    (r, last)
}

const GONE: (u64, u64) = (6, 9);

#[test]
fn a_lookup_over_an_unsealed_segment_before_the_marks_whose_last_batch_is_damaged_is_incomplete_until_it_is_taken_as_lost()
 {
    for fill in FILLS {
        let (mut r, last) = damaged(fill);
        let kept = without(&r.acked, GONE);
        let seen = new_reader(&mut r);
        assert_eq!((&seen.read, &seen.lost), (&kept, &vec![GONE]), "{fill:?}");
        assert_eq!(seen.spans.len(), 1);
        assert_eq!((seen.spans[0].0, seen.spans[0].1), (1, last.offset));
        let mut reader = r.reader();
        // The second of each pair answers from what the first kept.
        for _ in 0..2 {
            assert_eq!(look_up(&mut reader, &[]), (kept.clone(), false), "{fill:?}");
        }
        for _ in 0..2 {
            assert_eq!(look_up(&mut reader, &seen.spans), (kept.clone(), true));
        }
        let mut reader = r.reader();
        let all: BTreeSet<u64> = r.acked.keys().copied().collect();
        let (facts, complete) = look_up_at(&mut reader, &r.acked, &[]);
        assert_eq!((facts, complete), (kept.clone(), [10, 11].into()));
        let taken = look_up_at(&mut reader, &r.acked, &seen.spans);
        assert_eq!(taken, (kept, all), "{fill:?}");
    }
}

#[test]
fn a_reader_reports_the_damaged_end_of_an_unsealed_segment_before_the_marks_once_and_as_no_hole() {
    for fill in FILLS {
        // Read up to: nothing, a part of segment 1, all of it.
        for before in 0..=3 {
            let mut r = Rig::new();
            r.open();
            let mut live = r.reader();
            let mut seen = Seen::default();
            for (k, n) in [3, 2, 4].into_iter().enumerate() {
                if k == before {
                    seen.refresh(&mut live, 0);
                }
                r.write_facts(n);
            }
            if before == 3 {
                seen.refresh(&mut live, 0);
            }
            r.pass_seal_interval();
            r.write_facts(2);
            let last = layout(&r, 1).pop().unwrap();
            damage(&r, 1, (last.offset, last.end), fill);
            for _ in 0..3 {
                seen.refresh(&mut live, 11);
            }
            let new = new_reader(&mut r);
            assert_eq!(new.lost, [GONE], "{fill:?}");
            assert_eq!(seen, new, "{fill:?} after {before}");
            assert_eq!(new.read, without(&r.acked, GONE));
            assert_eq!(new.holes, []);
        }
        for part in [1, 3, 4, 9] {
            let (mut r, _) = damaged(fill);
            let mut parts = Seen::default();
            let mut reader = r.reader();
            loop {
                let (u, more) = reader.refresh_some(part).unwrap();
                parts.take(&u.events, 11);
                if !more {
                    break;
                }
            }
            assert_eq!(parts, new_reader(&mut r), "{fill:?} by {part}");
        }
    }
}

#[test]
fn an_end_reported_up_to_the_mark_is_not_reported_again_once_the_mark_has_left_the_segment() {
    for fill in FILLS {
        for more in [false, true] {
            let mut r = Rig::new();
            r.open();
            for n in [3, 2, 4] {
                r.write_facts(n);
            }
            let last = layout(&r, 1).pop().unwrap();
            damage(&r, 1, (last.offset, last.end), fill);
            let mut live = r.reader();
            let mut seen = Seen::default();
            seen.refresh(&mut live, 9);
            assert_eq!(look_up(&mut live, &seen.spans).0.len(), 5);
            assert_eq!((&seen.lost, seen.spans.len()), (&vec![GONE], 1));
            if more {
                // Positions 10 to 12, damaged too: only they are new.
                r.write_facts(3);
                let (_, p) = r.segment(1);
                let len = r.fs.read(&p).unwrap().len() as u64;
                damage(&r, 1, (last.end.min(len), len), Fill::Ones);
            }
            r.pass_seal_interval();
            r.write_facts(2);
            seen.refresh(&mut live, r.mark().last_sequence);
            seen.refresh(&mut live, r.mark().last_sequence);
            let want = if more {
                vec![GONE, (10, 12)]
            } else {
                vec![GONE]
            };
            assert_eq!((&seen.lost, &seen.holes), (&want, &vec![]), "{fill:?}");
            let mut left = without(&r.acked, GONE);
            if more {
                left = without(&left, (10, 12));
            }
            assert_eq!(seen.read, left);
            assert_eq!(look_up(&mut live, &seen.spans), (left, true), "{fill:?}");
        }
    }
}

/// Counts listings of the log and opens of the manifest, around a [`MemFs`].
#[derive(Debug)]
struct Counted {
    inner: MemFs,
    listings: Arc<AtomicU64>,
    manifests: Arc<AtomicU64>,
}

impl Fs for Counted {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        if path.ends_with("MANIFEST") {
            self.manifests.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        if path.ends_with("log") {
            self.listings.fetch_add(1, Ordering::SeqCst);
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
    fn space(&self, path: &Path) -> std::io::Result<Space> {
        self.inner.space(path)
    }
}

#[test]
fn a_healthy_segment_awaiting_its_seal_loses_nothing() {
    // The seal not begun, or stopped at any of its operations.
    for stop in [None, Some(0), Some(1), Some(2), Some(3), Some(4), Some(5)] {
        let mut r = awaiting();
        if let Some(n) = stop {
            r.fs.crash_after(n);
            r.seal();
            r.kill();
        }
        let whole = Seen {
            read: r.acked.clone(),
            ..Seen::default()
        };
        assert_eq!(new_reader(&mut r), whole, "{stop:?}");
        let mut reader = r.reader();
        assert_eq!(look_up(&mut reader, &[]), (r.acked.clone(), true));
        let all: BTreeSet<u64> = r.acked.keys().copied().collect();
        assert_eq!(
            look_up_at(&mut reader, &r.acked, &[]),
            (r.acked.clone(), all),
            "{stop:?}"
        );
    }
}

#[test]
fn a_segment_roll_costs_a_caught_up_reader_no_listing_and_no_manifest_read_for_the_end_left() {
    let mut r = Rig::new();
    r.open();
    r.write_facts(3);
    let (listings, manifests) = (Arc::default(), Arc::default());
    let fs = Counted {
        inner: r.fs.clone(),
        listings: Arc::clone(&listings),
        manifests: Arc::clone(&manifests),
    };
    let mut reader = LogReader::open(ReaderConfig::new(
        dir(),
        Arc::new(fs),
        r.clock.clone(),
        Some([1; 16]),
        [99; 16],
    ))
    .unwrap();
    let mut seen = Seen::default();
    seen.refresh(&mut reader, 0);
    let cost = || {
        (
            listings.swap(0, Ordering::SeqCst),
            manifests.swap(0, Ordering::SeqCst),
        )
    };
    cost();
    r.write_facts(1);
    seen.refresh(&mut reader, 0);
    let without_a_roll = cost();
    r.write_facts(1);
    r.create_ahead();
    r.pass_seal_interval();
    r.write_facts(1);
    assert_eq!(r.mark().file_id, 2);
    seen.refresh(&mut reader, 0);
    let with_a_roll = cost();
    assert_eq!(with_a_roll.0, 0);
    assert!(with_a_roll.1 <= without_a_roll.1 + 1, "{with_a_roll:?}");
    assert_eq!(seen.read, r.acked);
    assert!(seen.lost.is_empty() && seen.holes.is_empty());
}

#[test]
fn a_loss_a_start_recorded_at_the_end_of_a_segment_is_not_reported_again() {
    for fill in FILLS {
        for new_boot in [false, true] {
            let (mut r, _) = damaged(fill);
            let mut old = r.reader();
            let kept = without(&r.acked, GONE);
            assert_eq!(look_up(&mut old, &[]), (kept.clone(), false));
            r.kill();
            r.boot += u8::from(new_boot);
            let report = r.open();
            assert_eq!(report.to_seal, [1]);
            let losses: Vec<_> = report.losses.iter().filter(|l| certain(l)).collect();
            assert_eq!(losses.len(), 1);
            assert_eq!((losses[0].first, losses[0].last), (Some(6), Some(9)));
            for sealed in [false, true] {
                if sealed {
                    r.seal();
                    r.assert_no_fault();
                }
                assert_eq!(r.segment(1).0.sealed, sealed);
                let seen = new_reader(&mut r);
                assert_eq!((&seen.read, seen.named()), (&kept, BTreeSet::new()));
                assert_eq!(look_up(&mut old, &[]), (kept.clone(), true), "{fill:?}");
                let mut new = r.reader();
                assert_eq!(look_up(&mut new, &[]), (kept.clone(), true), "{fill:?}");
            }
        }
    }
}

/// The mark's segment ends before the mark, so that the entry of the start goes to the next one.
#[test]
fn a_loss_up_to_the_mark_that_a_start_recorded_is_not_reported_again_in_the_segment_the_mark_left()
{
    let (mut r, _, p, b) = three_batches();
    r.cut(&p, b[2].offset + 8);
    let report = r.open();
    r.lose(&report.losses[0]);
    r.write_facts(2);
    assert!(!r.segment(1).0.sealed);
    let seen = new_reader(&mut r);
    assert_eq!((&seen.read, seen.named()), (&r.acked, BTreeSet::new()));
    assert_eq!(look_up(&mut r.reader(), &[]), (r.acked.clone(), true));
}

/// Positions between K and the entry's own (rule 3).
#[test]
fn the_positions_before_a_recovery_entry_in_the_next_segment_are_not_reported_again() {
    let (mut r, _, p, b) = three_batches();
    r.cut(&p, b[2].offset + 8);
    let report = r.open();
    r.lose(&report.losses[0]);
    // The mark and the segment with the first entry are gone; the manifest still names positions up to 9 as used.
    r.kill();
    r.fs.remove_file(&r.segment(2).1).unwrap();
    r.fs.remove_file(&r.log("MARK")).unwrap();
    r.boot = 2;
    r.open();
    let entries = r.recovery_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!((entries[0].1.after, entries[0].0 > 1), (5, true));
    let entry = layout(&r, entries[0].0).remove(0).content.first_sequence;
    assert!(entry > 9, "{entry}");
    assert!(!r.segment(1).0.sealed);
    r.write_facts(2);
    let seen = new_reader(&mut r);
    assert_eq!((&seen.read, seen.named()), (&r.acked, BTreeSet::new()));
    assert_eq!(look_up(&mut r.reader(), &[]), (r.acked.clone(), true));
}

#[test]
fn a_damaged_end_before_a_mark_segment_that_does_not_read_is_one_range_up_to_the_mark() {
    for fill in FILLS {
        let (mut r, _) = damaged(fill);
        let mark = r.mark();
        damage(&r, 2, (0, mark.offset), fill);
        let seen = new_reader(&mut r);
        assert_eq!(seen.lost, [(6, 11)], "{fill:?}");
        assert_eq!(seen.spans, [(2, HEADER, mark.offset)]);
        let kept = without(&r.acked, (6, 11));
        assert_eq!((&seen.read, &seen.holes), (&kept, &vec![]));
        assert_eq!(look_up(&mut r.reader(), &[]), (kept.clone(), false));
        assert_eq!(look_up(&mut r.reader(), &seen.spans), (kept, true));
        r.kill();
        let report = r.open();
        let losses: BTreeSet<u64> = report
            .losses
            .iter()
            .filter(|l| certain(l))
            .flat_map(|l| l.first.unwrap()..=l.last.unwrap())
            .collect();
        assert_eq!(losses, seen.named());
    }
}

#[test]
fn the_damaged_header_of_the_marks_segment_leaves_the_end_before_it_to_its_first_batch() {
    for fill in [Fill::Ones, Fill::Zeros] {
        let (mut r, _) = damaged(fill);
        damage(&r, 2, (0, HEADER), fill);
        let seen = new_reader(&mut r);
        let kept = without(&r.acked, GONE);
        assert_eq!((&seen.read, seen.named()), (&kept, (6..=9).collect()));
        assert_eq!(look_up(&mut r.reader(), &[]), (kept.clone(), false));
        assert_eq!(look_up(&mut r.reader(), &seen.spans), (kept, true));
    }
}

#[test]
fn a_file_that_ends_inside_the_zero_bytes_of_its_last_batch_is_lost_to_a_reader_before_the_start() {
    for short in 1..=4 {
        let (mut r, n, p, b) = three_batches();
        let m = r.mark();
        let bytes = r.fs.read(&p).unwrap();
        assert!(bytes[(b[2].end - short) as usize..].iter().all(|&x| x == 0));
        r.cut(&p, b[2].end - short);
        let kept = without(&r.acked, GONE);
        let span = [(n.file_id, b[1].end, m.offset)];
        let seen = new_reader(&mut r);
        assert_eq!(
            (&seen.read, &seen.lost, &seen.spans[..]),
            (&kept, &vec![GONE], &span[..]),
            "{short}"
        );
        assert_eq!(look_up(&mut r.reader(), &[]), (kept.clone(), false));
        assert_eq!(look_up(&mut r.reader(), &span), (kept.clone(), true));
        let at = look_up_at(&mut r.reader(), &r.acked, &[]);
        assert_eq!(at, (kept.clone(), BTreeSet::new()));
        let at = look_up_at(&mut r.reader(), &r.acked, &span);
        assert_eq!(at, (kept, r.acked.keys().copied().collect()));
        let report = r.open();
        assert_eq!(report.losses, [expected_loss(Some(&b[1]), &m)], "{short}");
        assert_eq!(report.losses[0].bytes, span[0].2 - span[0].1);
    }
}

#[test]
fn a_lookup_and_a_pass_over_a_file_shorter_than_the_mark_give_the_region_to_the_marks_offset() {
    let (_, _, _, b) = three_batches();
    for cut in (0..b[2].end).step_by(8).chain([HEADER - 1, b[2].end - 1]) {
        let (mut r, n, p, _) = three_batches();
        let m = r.mark();
        r.cut(&p, cut);
        let from = b.iter().rfind(|x| x.end <= cut).map_or(HEADER, |x| x.end);
        let span = (n.file_id, from, m.offset);
        assert_eq!(new_reader(&mut r).spans, [span], "{cut}");
        let offered = RefCell::new(BTreeSet::new());
        r.reader()
            .lookup(&every(), &|f, a, z| {
                offered.borrow_mut().insert((f, a, z));
                true
            })
            .unwrap();
        assert_eq!(offered.into_inner(), [span].into(), "{cut}");
    }
}

/// The batches of one segment, by items, and whether it is sealed once it is left.
type Shape = (Vec<usize>, bool);

/// Where a damaged span starts: the segment, the batch and the share of what lies from there on.
#[derive(Clone, Copy, Debug)]
struct Place {
    segment: u8,
    batch: u8,
    /// In the header, not the batch.
    header: bool,
    at: u16,
    /// Bytes, or to the segment's end.
    length: Option<u16>,
    fill: Fill,
    /// Batches a live reader took before the damage, of those before it.
    read: u8,
}

fn shapes() -> impl Strategy<Value = Vec<Shape>> {
    let batches = prop::collection::vec(1usize..=5, 1..=3);
    prop::collection::vec((batches, any::<bool>()), 1..=4)
}

fn place() -> impl Strategy<Value = Place> {
    let length = prop_oneof![
        2 => Just(None),
        1 => (1u16..=300).prop_map(Some),
    ];
    let at = prop_oneof![
        3 => any::<u16>(),
        // In the last bytes of the batch, the zeros it ends in.
        2 => (0u16..=12).prop_map(|k| u16::MAX - k),
        1 => Just(0),
    ];
    let fill = prop::sample::select(FILLS.to_vec());
    let header = prop::bool::weighted(0.1);
    (
        any::<u8>(),
        any::<u8>(),
        header,
        at,
        length,
        fill,
        any::<u8>(),
    )
        .prop_map(|(segment, batch, header, at, length, fill, read)| Place {
            segment,
            batch,
            header,
            at,
            length,
            fill,
            read,
        })
}

/// A log of `shapes`, its writer stopped.
fn written(shapes: &[Shape], zeros: bool) -> Rig {
    let mut r = Rig::new();
    r.open();
    for (k, (batches, sealed)) in shapes.iter().enumerate() {
        for &n in batches {
            let mut items = r.facts(n);
            if zeros {
                for item in &mut items {
                    let Item::Fact(row) = item else { continue };
                    row.value = Value::F64(0);
                }
            }
            r.write(items);
        }
        if k + 1 < shapes.len() {
            r.pass_seal_interval();
            // The mark leaves the segment at the next commit.
            r.write_facts(1);
            if *sealed {
                r.seal();
            }
        }
    }
    r.assert_no_fault();
    r.w = None;
    r
}

/// The segment and bytes each of `places` damages, but for one in a segment with no batch, and the position up to
/// which a live reader reads first: it stops below all damage, as what it read before is not read again (Q-928).
fn spans_of(r: &Rig, places: &[Place]) -> (Vec<(Span, Fill)>, u64) {
    let mark = r.mark();
    let segments: Vec<u64> = r.segments().iter().map(|s| s.0.file_id).collect();
    let segments: Vec<u64> = segments
        .into_iter()
        .filter(|&f| f <= mark.file_id)
        .collect();
    let mut upto = u64::MAX;
    let mut spans = Vec::new();
    for place in places {
        let file_id = segments[usize::from(place.segment) % segments.len()];
        let batches = layout(r, file_id);
        if batches.is_empty() {
            continue;
        }
        let b = &batches[usize::from(place.batch) % batches.len()];
        // `at` u16::MAX - k is k bytes before the batch's end.
        let near_end = u64::from(u16::MAX - place.at);
        let from = if place.header {
            HEADER * u64::from(place.at) / (1 << 16)
        } else if near_end <= 12 {
            b.end - 1 - near_end
        } else {
            b.offset + (b.end - b.offset) * u64::from(place.at) / (1 << 16)
        };
        let end = if file_id == mark.file_id {
            mark.offset
        } else {
            r.fs.read(&r.segment(file_id).1).unwrap().len() as u64
        };
        let to = place.length.map_or(end, |l| end.min(from + u64::from(l)));
        let first = if place.header { &batches[0] } else { b };
        let below = first.content.first_sequence - 1;
        upto = upto.min(below * u64::from(place.read) / 255);
        spans.push(((file_id, from, to), place.fill));
    }
    (spans, upto)
}

/// Whether a start judges the log from its first position: with no batch or trailer left in the newest sealed segment.
fn judged_from_the_first(r: &Rig) -> bool {
    let newest = r.segments().into_iter().rfind(|(n, _)| n.sealed);
    newest.is_some_and(|(n, p)| {
        let bytes = r.fs.read(&p).unwrap();
        let s = scan(&bytes, &identity(&n), ScanLimit::End).unwrap();
        s.seal.is_none() && s.batches.is_empty()
    })
}

/// Checks that every way to read a log of `shapes` with `places` damaged names the same positions, and each
/// acknowledged one is read or named, never both.
fn check(shapes: &[Shape], places: &[Place], zeros: bool, new_boot: bool) {
    let mut r = written(shapes, zeros);
    let mark = r.mark();
    let (spans, upto) = spans_of(&r, places);
    let mut live = r.reader();
    let mut followed = Seen::default();
    let position = |sequence| Position {
        generation: 0,
        sequence,
    };
    let (u, _) = live.refresh_upto(usize::MAX, position(upto)).unwrap();
    followed.take(&u.events, mark.last_sequence);
    if upto % 2 == 0 {
        look_up(&mut live, &[]);
    }

    for ((file_id, from, to), fill) in spans {
        damage(&r, file_id, (from, to), fill);
    }

    let seen = new_reader(&mut r);
    let named = seen.named();
    for (p, item) in &r.acked {
        assert_ne!(
            seen.read.contains_key(p),
            named.contains(p),
            "{p}: {seen:?}"
        );
        assert!(seen.read.get(p).is_none_or(|i| i == item), "{p}");
    }
    assert!(named.iter().all(|p| r.acked.contains_key(p)), "{seen:?}");
    let total: u64 = seen.lost.iter().map(|(a, z)| z - a + 1).sum();
    assert_eq!(total as usize, named.len(), "once: {seen:?}");
    // A sealed segment's end is a region and a hole over the same positions.
    let lost: BTreeSet<u64> = seen.lost.iter().flat_map(|&(a, z)| a..=z).collect();
    assert_eq!(lost, named, "{seen:?}");

    followed.refresh(&mut live, mark.last_sequence);
    assert_eq!(
        (&followed.read, followed.named()),
        (&seen.read, named.clone())
    );
    followed.refresh(&mut live, mark.last_sequence);
    assert_eq!(followed.lost, seen.lost);

    for reader in [&mut r.reader(), &mut live] {
        let (facts, whole) = look_up(reader, &[]);
        assert!(facts == seen.read && whole == named.is_empty(), "{seen:?}");
        assert_eq!(look_up(reader, &seen.spans), (seen.read.clone(), true));
        for k in 0..seen.spans.len() {
            let mut less = seen.spans.clone();
            less.remove(k);
            assert!(!look_up(reader, &less).1, "{seen:?}");
        }
    }

    let from_the_first = judged_from_the_first(&r);
    r.kill();
    r.boot += u8::from(new_boot);
    let report = r.open();
    let mut after = new_reader(&mut r);
    let found = report.losses.iter().filter(|l| certain(l));
    let mut then: BTreeSet<u64> = found
        .flat_map(|l| l.first.unwrap()..=l.last.unwrap())
        .collect();
    then.extend(after.named());
    if from_the_first {
        then.retain(|p| !seen.read.contains_key(p));
    }
    assert_eq!(then, named, "{report:?} then {after:?}");
    after.read.retain(|p, _| r.acked.contains_key(p));
    assert_eq!(after.read, seen.read);
}

fn place_of(segment: u8, header: bool) -> Place {
    Place {
        segment,
        batch: 0,
        header,
        at: 0,
        length: None,
        fill: Fill::Ones,
        read: 0,
    }
}

/// The reader looked everything up before the damage.
#[test]
fn a_segment_damaged_whole_is_one_loss_to_a_lookup_that_read_the_trailer_before_it() {
    let shapes = [(vec![1], false), (vec![1], true), (vec![1], false)];
    let places = [place_of(0, false), place_of(1, true)];
    check(&shapes, &places, false, false);
}

/// The reader found the end of the segment before it whole, before the damage.
#[test]
fn a_segment_damaged_whole_after_a_lookup_is_lost_at_the_end_of_the_one_before_it() {
    let shapes = vec![(vec![1], false); 4];
    let places = [place_of(0, false), place_of(2, true)];
    check(&shapes, &places, false, false);
}

/// The reader kept the seal index of the segment before it, whose seal is then damaged too.
#[test]
fn a_segment_damaged_whole_is_one_loss_to_a_lookup_that_kept_the_index_of_the_one_before_it() {
    let shapes = [
        (vec![1], false),
        (vec![1, 1, 1], false),
        (vec![1], true),
        (vec![1], false),
    ];
    let seal = Place {
        batch: 3,
        at: u16::MAX,
        fill: Fill::Zeros,
        ..place_of(1, false)
    };
    check(&shapes, &[seal, place_of(2, true)], false, false);
}

proptest! {
    #[test]
    fn every_way_to_read_a_damaged_log_names_the_same_lost_positions(
        shapes in shapes(),
        places in prop::collection::vec(place(), 1..=3),
        zeros in any::<bool>(),
        new_boot in any::<bool>(),
    ) {
        check(&shapes, &places, zeros, new_boot);
    }
}

#[test]
fn a_segment_missing_after_one_awaiting_its_seal_is_lost_at_the_end_of_that_one() {
    let mut r = awaiting();
    r.pass_seal_interval();
    r.write_facts(1);
    assert_eq!(r.mark().file_id, 3);
    r.fs.remove_file(&r.segment(2).1).unwrap();
    let kept = without(&r.acked, (10, 11));
    let seen = new_reader(&mut r);
    assert_eq!((&seen.read, &seen.lost), (&kept, &vec![(10, 11)]));
    assert_eq!((seen.spans.len(), seen.spans[0].0), (1, 1));
    assert_eq!(look_up(&mut r.reader(), &[]), (kept.clone(), false));
    assert_eq!(look_up(&mut r.reader(), &seen.spans), (kept.clone(), true));
    r.kill();
    let report = r.open();
    let losses: Vec<_> = report.losses.iter().map(|l| (l.first, l.last)).collect();
    assert_eq!(losses, [(Some(10), Some(11))]);
    let after = new_reader(&mut r);
    assert_eq!((after.read, after.lost), (kept, vec![]));
}
