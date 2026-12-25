//! A sealed segment of an earlier generation damaged to its end: what lies between the last batch read and the
//! segment's known end is lost, in its own generation, once (`spec.md` §3 Recovery rule 2, Q-13337 (b)).

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::manifest::{LossCause, LostRange, RECORD_LOST_RANGE, encode_record, read_manifest};
use kvik_log::name::SegmentName;
use kvik_log::reader::{LogReader, ReadEvent, ReaderError, TAIL, Wanted};
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::setaside::{RestoredEnd, SetAside};
use kvik_log::writer::Position;
use proptest::prelude::*;

use super::rig::*;

/// What a reader says, in order, with the byte span of each region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Seen {
    Read(u32, u64, u64),
    /// (generation, first, last): `last` is `None` where the event gives no end.
    Lost(u32, u64, Option<u64>),
    Hole(u32, u64, u64),
}
pub(super) use Seen::{Hole, Lost, Read};

/// The byte span of a region, with its segment.
pub(super) type Span = (u64, u64, u64);

pub(super) fn seen(events: &[ReadEvent]) -> (Vec<Seen>, Vec<Span>) {
    let mut out = Vec::new();
    let mut spans = Vec::new();
    // The last position read or known lost.
    let mut known = (0, 0);
    for e in events {
        match e {
            ReadEvent::Batch(b) => {
                let g = b.first.generation;
                out.push(Read(g, b.first.sequence, b.last.sequence));
                known = known.max((g, b.last.sequence));
            }
            ReadEvent::Corruption {
                file_id,
                generation: g,
                region,
                through,
                ..
            } => {
                let before =
                    region
                        .last_sequence_before
                        .unwrap_or(if known.0 == *g { known.1 } else { 0 });
                let last = region.first_sequence_after.map(|s| s - 1).or(*through);
                out.push(Lost(*g, before + 1, last));
                spans.push((*file_id, region.start, region.end));
                known = known.max((*g, last.unwrap_or(before)));
            }
            ReadEvent::Hole { first, last, .. } => {
                out.push(Hole(first.generation, first.sequence, last.sequence));
            }
            ReadEvent::Void { .. } => panic!("{e:?}"),
        }
    }
    (out, spans)
}

/// The losses and holes among `seen`.
pub(super) fn missing(seen: &[Seen]) -> Vec<Seen> {
    let is_read = |s: &&Seen| matches!(s, Read(..));
    seen.iter().filter(|s| !is_read(s)).copied().collect()
}

/// A log of a restored store, with the ends it was restored to.
#[derive(Clone, Debug)]
pub(super) struct Log {
    pub(super) fs: MemFs,
    pub(super) set_aside: SetAside,
}

impl Log {
    pub(super) fn of((r, set_aside): (Rig, SetAside)) -> Self {
        let fs = r.fs.snapshot();
        Self { fs, set_aside }
    }

    pub(super) fn copy(&self) -> Self {
        Self {
            fs: self.fs.snapshot(),
            set_aside: self.set_aside.clone(),
        }
    }

    pub(super) fn reader(&self) -> LogReader {
        reader(Arc::new(self.fs.clone()), &self.set_aside, 1)
    }

    pub(super) fn read(&self) -> (Vec<Seen>, Vec<Span>) {
        seen(&self.reader().refresh().unwrap().events)
    }

    pub(super) fn missing(&self) -> Vec<Seen> {
        missing(&self.read().0)
    }

    pub(super) fn segments(&self, generation: u32) -> Vec<SegmentName> {
        let mut v: Vec<SegmentName> = self
            .fs
            .paths()
            .iter()
            .filter_map(|p| SegmentName::parse(p.file_name()?.to_str()?))
            .filter(|n| n.sealed && n.generation == generation)
            .collect();
        v.sort_by_key(|n| n.file_id);
        v
    }

    pub(super) fn bytes(&self, n: SegmentName) -> Vec<u8> {
        self.fs.read(&log_path(&n.to_string())).unwrap()
    }

    pub(super) fn layout(&self, n: SegmentName) -> Layout {
        let bytes = self.bytes(n);
        let id = SegmentIdentity {
            store_id: STORE_ID,
            file_id: n.file_id,
            generation: n.generation,
        };
        let rep = scan(&bytes, &id, ScanLimit::End).unwrap();
        Layout {
            batches: rep
                .batches
                .iter()
                .map(|b| (b.commit.first_sequence, b.commit.last_sequence, b.offset))
                .collect(),
            seal: rep.seal.unwrap().start,
        }
    }

    /// Damages `n` from byte `from` to its end.
    pub(super) fn damage(&self, n: SegmentName, from: u64, fill: Fill) {
        let path = log_path(&n.to_string());
        let left = self.bytes(n).len() - from as usize;
        match fill {
            Fill::Ones => self.fs.poke(&path, from as usize, &vec![0xff; left]),
            Fill::Zeros => self.fs.poke(&path, from as usize, &vec![0; left]),
            Fill::Cut => {
                let f = self.fs.open(&path, OpenMode::ReadWrite).unwrap();
                f.set_len(from).unwrap();
                f.sync_all().unwrap();
            }
        }
    }

    /// Damages `n` from its batch `k`; returns the last sequence before it, and `n`'s last.
    pub(super) fn damage_from(&self, n: SegmentName, k: usize, fill: Fill) -> (u64, u64) {
        let l = self.layout(n);
        self.damage(n, l.batches[k].2, fill);
        (l.batches[k].0 - 1, l.last())
    }

    pub(super) fn remove(&self, n: SegmentName) {
        self.fs.remove_file(&log_path(&n.to_string())).unwrap();
    }

    pub(super) fn spoil_header(&self, n: SegmentName) {
        self.fs.poke(&log_path(&n.to_string()), 0, &[0xff; 64]);
    }

    /// Records the positions `first..=last` of generation 0 as lost with segment `file_id`.
    pub(super) fn record_lost(&self, file_id: u64, first: u64, last: u64) {
        let path = dir().join("MANIFEST");
        let bytes = self.fs.read(&path).unwrap();
        let epoch = read_manifest(&bytes, &STORE_ID).unwrap().last_epoch() + 1;
        let lost = LostRange {
            identity: (0, first),
            first: (0, first),
            last: (0, last),
            file_id,
            offset: 0,
            length: 0,
            cause: LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
            positions: None,
        };
        let f = self.fs.open(&path, OpenMode::ReadWrite).unwrap();
        let record = encode_record(RECORD_LOST_RANGE, epoch, 1, T0, Some(&lost));
        f.write_at(&record, bytes.len() as u64).unwrap();
        f.sync_all().unwrap();
    }

    /// Whether a lookup of every fact, by `r` or a new reader, is complete with `lost` taken as lost.
    pub(super) fn looks_whole(&self, r: &mut LogReader, lost: &[Span]) -> bool {
        let every = Wanted {
            series_id: 5,
            from: i64::MIN,
            to: i64::MAX,
        };
        let taken = |f, a, z| {
            let holds = |l: &Span| l.0 == f && l.1 <= a && z <= l.2;
            z != TAIL && lost.iter().any(holds)
        };
        r.lookup(&[every], &taken).unwrap().complete == [true]
    }
}

pub(super) struct Layout {
    /// Each batch's first and last sequence and its offset.
    pub(super) batches: Vec<(u64, u64, u64)>,
    seal: u64,
}

impl Layout {
    pub(super) fn first(&self) -> u64 {
        self.batches[0].0
    }

    pub(super) fn last(&self) -> u64 {
        self.batches.last().unwrap().1
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Fill {
    Ones,
    Zeros,
    Cut,
}

pub(super) const FILLS: [Fill; 3] = [Fill::Ones, Fill::Zeros, Fill::Cut];

/// Generation 0 restored up to `aside` positions before its end, and generation 1 after it.
pub(super) fn log(aside: u64) -> Log {
    Log::of(restored_log(aside))
}

/// Five segments of generation 0 and three of generation 1, both older, and generation 2.
pub(super) fn twice_restored() -> Log {
    static LOG: OnceLock<Log> = OnceLock::new();
    let made = LOG.get_or_init(|| {
        let (first, set_aside) = restored_log(0);
        let files = sealed_files(&first);
        let one = Log::of((first, set_aside.clone()));
        let end = one.layout(*one.segments(1).last().unwrap()).last();
        let mut start = generation_start(0);
        start.generation = 2;
        let mut ends = set_aside.ends().to_vec();
        ends.push(RestoredEnd {
            generation: 2,
            end: (1, end),
        });
        start.set_aside = SetAside::new(ends);
        let set_aside = start.set_aside.clone();
        let mut r = restored_from(&files, start, cfg());
        r.open();
        fill(&mut r, 2);
        r.submit(vec![fact(5, 9_000)]);
        r.drain();
        Log::of((r, set_aside))
    });
    made.copy()
}

#[test]
fn a_damaged_end_of_the_last_segment_of_an_older_generation_is_reported_to_its_restored_end() {
    for aside in [0, 3] {
        for fill in FILLS {
            for k in [0, 2] {
                let log = log(aside);
                let n = log.segments(0)[4];
                let (held, last) = log.damage_from(n, k, fill);
                let want = [Lost(0, held + 1, Some(last - aside))];
                assert_eq!(log.missing(), want, "aside {aside}, {fill:?} from {k}");
            }
        }
    }
}

#[test]
fn a_damaged_end_of_an_inner_segment_of_an_older_generation_is_reported_to_the_next_segments_base_and_as_no_hole()
 {
    for (aside, fill) in [
        (0, Fill::Ones),
        (0, Fill::Zeros),
        (0, Fill::Cut),
        (3, Fill::Ones),
    ] {
        for (s, k) in [(0, 1), (2, 0), (2, 3), (3, 5)] {
            let log = log(aside);
            let old = log.segments(0);
            let next = log.layout(old[s + 1]).first();
            let (held, last) = log.damage_from(old[s], k, fill);
            assert_eq!(last, next - 1);
            let want = [Lost(0, held + 1, Some(last))];
            assert_eq!(log.missing(), want, "{fill:?} from {k} of {s}");
        }
    }
}

#[test]
fn a_damaged_end_past_the_restored_end_is_no_loss_and_no_hole() {
    // The restored end lies in the segment before the damaged one, or below the damage in the same one.
    for (aside, s, k) in [(15, 4, 2), (15, 3, 5), (9, 4, 4)] {
        let log = log(aside);
        let n = log.segments(0)[s];
        assert!(log.layout(n).batches[k].0 > log.set_aside.through_of(0).unwrap());
        log.damage_from(n, k, Fill::Ones);
        assert_eq!(log.missing(), [], "aside {aside}, segment {s}");
    }
}

#[test]
fn the_damaged_end_of_a_segment_is_reported_in_its_own_generation_with_several_restores() {
    let clean = twice_restored();
    assert_eq!(clean.missing(), []);
    let mut want = Vec::new();
    for (g, s) in [(0, 1), (0, 4), (1, 0), (1, 2)] {
        let log = clean.copy();
        let (held, last) = log.damage_from(log.segments(g)[s], 2, Fill::Ones);
        assert_eq!(log.missing(), [Lost(g, held + 1, Some(last))]);
        want.push(Lost(g, held + 1, Some(last)));
    }
    let log = clean.copy();
    for (g, s) in [(0, 1), (0, 4), (1, 0), (1, 2)] {
        log.damage_from(log.segments(g)[s], 2, Fill::Ones);
    }
    assert_eq!(log.missing(), want);
}

#[test]
fn a_damaged_end_is_reported_once_whatever_the_part_size_and_over_repeated_refreshes() {
    for s in [1, 4] {
        let log = log(0);
        let (held, last) = log.damage_from(log.segments(0)[s], 2, Fill::Ones);
        let whole = log.read().0;
        assert_eq!(missing(&whole), [Lost(0, held + 1, Some(last))]);
        let mut r = log.reader();
        r.refresh().unwrap();
        for _ in 0..2 {
            assert_eq!(r.refresh().unwrap().events, []);
        }
        for part in [1, 2, 5] {
            for bounded in [false, true] {
                let mut r = log.reader();
                let upto = r.state().durable;
                let mut events = Vec::new();
                for _ in 0..2 {
                    loop {
                        let (u, more) = if bounded {
                            r.refresh_upto(part, upto).unwrap()
                        } else {
                            r.refresh_some(part).unwrap()
                        };
                        events.extend(u.events);
                        if !more {
                            break;
                        }
                    }
                }
                assert_eq!(seen(&events).0, whole, "parts of {part}, {bounded}");
            }
        }
    }
}

#[test]
fn a_damaged_end_in_a_restored_store_with_nothing_written_since_is_reported_once() {
    let (r, set_aside) = restored_log(0);
    let start = generation_start(set_aside.through_of(0).unwrap());
    let mut files = sealed_files(&r);
    files.retain(|(n, _)| n.generation == 0);
    let log = Log::of((restored_from(&files, start, cfg()), set_aside));
    let (held, last) = log.damage_from(log.segments(0)[4], 2, Fill::Ones);
    let mut r = log.reader();
    let events = r.refresh().unwrap().events;
    assert_eq!(missing(&seen(&events).0), [Lost(0, held + 1, Some(last))]);
    assert_eq!(r.refresh().unwrap().events, []);
}

#[test]
fn a_damaged_end_before_a_segment_with_a_damaged_header_ends_at_its_first_batch() {
    let log = log(0);
    let old = log.segments(0);
    let (held, _) = log.damage_from(old[1], 2, Fill::Ones);
    log.spoil_header(old[2]);
    let next = log.layout(old[2]);
    assert_eq!(log.missing(), [Lost(0, held + 1, Some(next.first() - 1))]);
    // Its first batch damaged too: nothing tells the two losses apart.
    let at = next.batches[0].2 as usize;
    let path = log_path(&old[2].to_string());
    log.fs.poke(&path, at + 40, &[0xff; 8]);
    let through = next.batches[1].0 - 1;
    let (all, _) = log.read();
    assert_eq!(missing(&all)[0], Lost(0, held + 1, Some(through)));
    assert_eq!(missing(&all)[1..], [Lost(0, through + 1, Some(through))]);
}

#[test]
fn a_damaged_end_before_a_segment_damaged_whole_covers_it_once() {
    let clean = log(0);
    let old = clean.segments(0);
    let last = clean.layout(old[2]).last();
    for header in [true, false] {
        let log = clean.copy();
        let (held, inner) = log.damage_from(old[1], 2, Fill::Ones);
        log.damage(old[2], if header { 0 } else { 64 }, Fill::Ones);
        let want = if header {
            vec![Lost(0, held + 1, Some(last))]
        } else {
            vec![
                Lost(0, held + 1, Some(inner)),
                Lost(0, inner + 1, Some(last)),
            ]
        };
        let (all, spans) = log.read();
        assert_eq!(missing(&all), want);
        assert!(!log.looks_whole(&mut log.reader(), &[]));
        assert!(log.looks_whole(&mut log.reader(), &spans));
    }
}

#[test]
fn a_damaged_trailer_alone_loses_no_position() {
    for aside in [0, 3] {
        for s in [1, 4] {
            for fill in FILLS {
                let log = log(aside);
                let clean = log.read();
                let n = log.segments(0)[s];
                let len = log.bytes(n).len() as u64;
                for from in [len - 8, log.layout(n).seal] {
                    let log = log.copy();
                    log.damage(n, from, fill);
                    assert_eq!(log.read(), clean, "{fill:?} from {from} of {len}");
                    assert!(log.looks_whole(&mut log.reader(), &[]));
                }
            }
        }
    }
}

#[test]
fn a_segment_missing_after_a_damaged_end_is_still_missing() {
    let (r, set_aside) = restored_log(0);
    let old = segments(&r, 0);
    list_sealed(&r, old[2]);
    remove(&r, old[2]);
    let log = Log::of((r, set_aside));
    let is_missing = |log: &Log| match log.reader().refresh() {
        Err(ReaderError::SegmentMissing { file_id }) => assert_eq!(file_id, old[2].file_id),
        got => panic!("{got:?}"),
    };
    is_missing(&log);
    log.damage_from(old[1], 2, Fill::Ones);
    is_missing(&log);
}

/// Q-13628.
#[test]
fn a_damaged_end_below_a_recorded_range_of_a_later_file_stops_below_it() {
    let clean = log(0);
    let old = clean.segments(0);
    for (s, gone) in [(3, 4), (1, 2)] {
        let log = clean.copy();
        let lost = log.layout(old[gone]);
        log.remove(old[gone]);
        log.record_lost(old[gone].file_id, lost.first(), lost.last());
        assert_eq!(log.missing(), []);
        let (held, _) = log.damage_from(old[s], 2, Fill::Ones);
        let want = [Lost(0, held + 1, Some(lost.first() - 1))];
        assert_eq!(log.missing(), want, "before {gone}");
    }
}

/// Q-13337 (a).
#[test]
fn a_damaged_end_with_no_known_end_is_reported_open_ended() {
    for fill in FILLS {
        let mut log = log(0);
        log.set_aside = SetAside::default();
        let (held, _) = log.damage_from(log.segments(0)[4], 2, fill);
        assert_eq!(log.missing(), [Lost(0, held + 1, None)], "{fill:?}");
    }
}

/// Q-13337 (a).
#[test]
fn a_reader_that_read_the_trailer_before_the_damage_gives_the_range_a_new_reader_does() {
    let mut log = log(0);
    log.set_aside = SetAside::default();
    let mut r = log.reader();
    assert!(log.looks_whole(&mut r, &[]));
    let (held, _) = log.damage_from(log.segments(0)[4], 2, Fill::Ones);
    let (all, spans) = seen(&r.refresh().unwrap().events);
    assert_eq!(missing(&all), [Lost(0, held + 1, None)]);
    assert_eq!((all, spans), log.read());
}

/// Q-13629.
#[test]
fn seal_blocks_with_no_trailer_and_no_known_end_are_no_loss() {
    let mut log = log(0);
    log.set_aside = SetAside::default();
    let n = log.segments(0)[4];
    let clean = log.read();
    log.damage(n, log.bytes(n).len() as u64 - 8, Fill::Ones);
    assert_eq!(log.read(), clean);
    assert!(log.looks_whole(&mut log.reader(), &[]));
}

#[test]
fn a_lookup_over_a_damaged_end_is_incomplete_until_its_region_is_taken_as_lost() {
    for (s, aside) in [(1, 0), (4, 0), (4, 3)] {
        for fill in FILLS {
            let log = log(aside);
            assert!(log.looks_whole(&mut log.reader(), &[]));
            log.damage_from(log.segments(0)[s], 2, fill);
            let mut r = log.reader();
            for _ in 0..2 {
                assert!(!log.looks_whole(&mut r, &[]), "{fill:?} in {s}");
            }
            let (_, spans) = log.read();
            assert_eq!(spans.len(), 1);
            for _ in 0..2 {
                assert!(log.looks_whole(&mut r, &spans), "{fill:?} in {s}");
            }
            assert!(!log.looks_whole(&mut r, &[]));
        }
    }
}

#[test]
fn a_lookup_that_cannot_tell_where_a_damaged_end_ends_is_incomplete() {
    let log = log(0);
    let old = log.segments(0);
    // Event times of the second segment alone (`fill`), so that the lookup needs nothing of the third.
    let within = |series_id| Wanted {
        series_id,
        from: T0 + 100,
        to: T0 + 149,
    };
    let every = |_, _, _| true;
    let mut r = log.reader();
    // Reads every segment's index and header, and no batch of a sealed one.
    assert_eq!(r.lookup(&[within(6)], &every).unwrap().complete, [true]);
    log.damage_from(old[1], 2, Fill::Ones);
    log.fs.fail_reads(Some(&old[2].to_string()));
    for _ in 0..2 {
        assert_eq!(r.lookup(&[within(5)], &every).unwrap().complete, [false]);
    }
    log.fs.fail_reads(None);
    assert_eq!(r.lookup(&[within(5)], &every).unwrap().complete, [true]);
}

#[test]
fn in_the_current_generation_only_the_marks_segment_has_a_torn_tail() {
    let log = log(0);
    let new = log.segments(1);
    for fill in FILLS {
        let log = log.copy();
        let (held, last) = log.damage_from(new[1], 2, fill);
        let (all, spans) = log.read();
        assert_eq!(missing(&all), [Lost(1, held + 1, Some(last))], "{fill:?}");
        assert_eq!(spans.len(), 1);
        assert!(!log.looks_whole(&mut log.reader(), &[]));
        assert!(log.looks_whole(&mut log.reader(), &spans));
    }
    let open = log
        .fs
        .paths()
        .into_iter()
        .find_map(|p| {
            SegmentName::parse(p.file_name()?.to_str()?)
                .filter(|n| !n.sealed && n.file_id == new[2].file_id + 1)
        })
        .unwrap();
    let last = log.layout(new[2]).last();
    log.fs
        .poke(&log_path(&open.to_string()), 64 + 40, &[0xff; 8]);
    let (all, _) = log.read();
    assert_eq!(missing(&all), [Lost(1, last + 1, None)]);
}

#[derive(Clone, Copy, Debug)]
enum Damage {
    /// From this share, in 1/65,536, of the segment to its end.
    End(u16, Fill),
    Header,
    /// The header and what follows it, up to this share of the batches: the seal still reads. In fixed cases only, as
    /// a reader that kept the segment's index does not miss a batch it needs no fact of.
    Head(u16),
    /// The whole file.
    Missing,
}

fn damages() -> impl Strategy<Value = Vec<(usize, Damage)>> {
    let fill = prop::sample::select(FILLS.to_vec());
    // Offsets in the header and just past it are drawn often: those of a segment damaged whole.
    let from = prop_oneof![3 => any::<u16>(), 1 => 0u16..1_024];
    let damage = prop_oneof![
        4 => (from, fill).prop_map(|(at, f)| Damage::End(at, f)),
        1 => Just(Damage::Header),
        3 => Just(Damage::Missing),
    ];
    prop::collection::vec((0usize..10, damage), 1..4)
}

/// Every position a pass by `r`, in parts of `part`, reads or names, each once, and the spans of the losses. A hole may lie
/// over positions a loss names, and a loss with no end in the mark's generation is the hole after it.
fn once(r: &mut LogReader, part: usize, ends: [u64; 2]) -> Named {
    once_after(Vec::new(), r, part, ends)
}

/// [`once`] for a reader that has given `events`.
fn once_after(mut events: Vec<ReadEvent>, r: &mut LogReader, part: usize, ends: [u64; 2]) -> Named {
    loop {
        let (u, more) = r.refresh_some(part).unwrap();
        events.extend(u.events);
        if !more {
            break;
        }
    }
    let (all, spans) = seen(&events);
    let (mut read, mut lost, mut holed) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    let (mut holes, mut headless) = (false, false);
    for s in &all {
        let (g, a, z) = match *s {
            Read(g, a, z) => (g, a, z),
            Lost(g, a, z) => {
                let end = ends.get(g as usize);
                assert!(end.is_none_or(|&e| z.unwrap() <= e), "{s:?} past the end");
                (g, a, z.unwrap_or(a - 1))
            }
            Hole(g, a, z) => {
                holes = true;
                headless |= a == 1;
                (g, a, z)
            }
        };
        for q in a..=z {
            let new = !read.contains(&(g, q)) && !lost.contains(&(g, q));
            assert!(new, "{g}:{q} twice in {all:?}");
            // Of a batch the restored end lies in, and of a hole past it, what is in force.
            if ends.get(g as usize).is_some_and(|&e| q > e) {
                continue;
            }
            match s {
                Read(..) => read.insert((g, q)),
                Lost(..) => lost.insert((g, q)),
                Hole(..) => holed.insert((g, q)),
            };
        }
    }
    assert!(read.is_disjoint(&holed), "{all:?}");
    lost.extend(holed);
    Named {
        read,
        lost,
        spans,
        holes,
        headless,
    }
}

struct Named {
    read: BTreeSet<(u32, u64)>,
    lost: BTreeSet<(u32, u64)>,
    spans: Vec<Span>,
    holes: bool,
    /// A hole from a generation's first position.
    headless: bool,
}

impl std::fmt::Debug for Named {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "lost {:?}, spans {:?}, holes {}",
            self.lost, self.spans, self.holes
        )
    }
}

/// Checks that every position in force, generations 0 and 1 restored up to `ends`, is read or named, never both, and
/// that a pass, a reader that read what lies below the damage before it, a lookup and the next start name the same.
fn check(damages: &[(usize, Damage)], ends: [u64; 2], part: usize) {
    let mut log = twice_restored();
    let restored = |(generation, end): (usize, &u64)| RestoredEnd {
        generation: generation as u32 + 1,
        end: (generation as u32, *end),
    };
    log.set_aside = SetAside::new(ends.iter().enumerate().map(restored).collect());
    let whole = once(&mut log.reader(), usize::MAX, ends);
    assert_eq!((whole.lost.len(), whole.holes), (0, false));
    let segments = [0, 1, 2].map(|g| log.segments(g)).concat();
    let lowest = segments[damages.iter().map(|d| d.0).min().unwrap()];
    let mut live = log.reader();
    let below = Position {
        generation: lowest.generation,
        sequence: log.layout(lowest).first() - 1,
    };
    let (before, _) = live.refresh_upto(usize::MAX, below).unwrap();
    assert_eq!(missing(&seen(&before.events).0), []);
    assert!(log.looks_whole(&mut live, &[]));
    let is_missing = |s: usize| {
        damages
            .iter()
            .any(|d| d.0 == s && matches!(d.1, Damage::Missing))
    };
    for &(s, d) in damages {
        let n = segments[s];
        // Without its header a segment does not show the positions missing before it.
        let shows = s == 0 || segments[s - 1].generation != n.generation || !is_missing(s - 1);
        if !log.fs.paths().contains(&log_path(&n.to_string())) {
            continue;
        }
        let len = log.bytes(n).len() as u64;
        match d {
            Damage::End(at, fill) => log.damage(n, len * u64::from(at) / 65_536, fill),
            Damage::Header if len >= 64 && shows => log.spoil_header(n),
            Damage::Head(at) if len >= 64 && shows => {
                let id = SegmentIdentity {
                    store_id: STORE_ID,
                    file_id: n.file_id,
                    generation: n.generation,
                };
                let seal = scan(&log.bytes(n), &id, ScanLimit::End).unwrap().seal;
                let batches = seal.map_or(len, |s| s.start) - 64;
                let to = 65 + (batches - 1) * u64::from(at) / 65_535;
                let ones = vec![0xff; to as usize];
                log.fs.poke(&log_path(&n.to_string()), 0, &ones);
            }
            Damage::Header | Damage::Head(_) => {}
            Damage::Missing => log.remove(n),
        }
    }
    let got = once(&mut log.reader(), part, ends);
    let met: BTreeSet<_> = got.read.union(&got.lost).copied().collect();
    assert!(met == whole.read, "{got:?}");

    let after = once_after(before.events, &mut live, part, ends);
    assert!(
        (&after.read, &after.lost) == (&got.read, &got.lost),
        "{after:?}, {got:?}"
    );
    assert_eq!(live.refresh().unwrap().events, []);
    let gone = damages.iter().any(|d| matches!(d.1, Damage::Missing));
    let mut new = log.reader();
    // A reader that took a fact from a segment now gone answers nothing as whole (Q-1066), and a lookup judges the
    // holes between segments present alone.
    let readers = std::iter::once(&mut new).chain((!gone).then_some(&mut live));
    for r in readers.filter(|_| !got.headless) {
        // No caller can take a hole as lost, but with a region at the head of the segment after it (Q-951).
        let whole = log.looks_whole(r, &got.spans);
        let at_head = got.spans.iter().any(|s| s.1 == 64);
        assert!(whole != got.holes || (whole && at_head), "{got:?}");
        // One past the restored end counts too.
        let whole = got.lost.is_empty() && !got.holes;
        assert_eq!(log.looks_whole(r, &[]), whole, "{got:?}");
        for k in 0..got.spans.len() {
            let mut less = got.spans.clone();
            less.remove(k);
            assert!(!log.looks_whole(r, &less), "without {k} of {got:?}");
        }
    }

    let mut start = generation_start(0);
    start.generation = 2;
    start.set_aside = log.set_aside.clone();
    let mut r = Rig::on(log.fs.clone(), cfg(), Some(start));
    let losses = r.open().losses;
    let mut then = once(&mut log.reader(), part, ends);
    then.lost.extend(
        losses
            .iter()
            .flat_map(|l| (l.first.unwrap()..=l.last.unwrap()).map(|q| (2, q))),
    );
    then.lost.retain(|p| !got.read.contains(p));
    assert_eq!(then.lost, got.lost, "{losses:?}");
}

/// The last positions of generations 0 and 1.
fn lasts() -> [u64; 2] {
    let log = twice_restored();
    [0, 1].map(|g| log.set_aside.through_of(g).unwrap())
}

#[test]
fn the_last_two_segments_of_a_generation_damaged_whole_past_its_restored_end_lose_nothing() {
    let whole = Damage::End(0, Fill::Ones);
    check(&[(4, whole), (3, whole)], [5, 0], 1);
}

/// The middle one keeps its trailer.
#[test]
fn three_segments_of_an_older_generation_that_read_nothing_are_one_loss_to_a_lookup() {
    let whole = Damage::End(0, Fill::Ones);
    let middle = Damage::Head(u16::MAX);
    check(&[(1, whole), (2, middle), (3, whole)], lasts(), 1);
}

/// The reader kept what it read of the segment before the damage.
#[test]
fn a_loss_at_the_head_of_an_older_segment_is_one_loss_to_a_lookup_that_kept_the_one_before_it() {
    for at in [0, u16::MAX] {
        let trailer = Damage::End(u16::MAX, Fill::Ones);
        check(&[(1, trailer), (2, Damage::Head(at))], lasts(), 1);
    }
}

proptest! {
    #[test]
    fn every_position_of_a_damaged_older_segment_is_read_or_reported_never_both(
        damages in damages(),
        shares in [0u64..=16, 0u64..=16],
        part in prop_oneof![1usize..12, Just(usize::MAX)],
    ) {
        // A share of 12 to 16 is the whole generation.
        let lasts = lasts();
        let ends = [0, 1].map(|g| lasts[g] * shares[g].min(12) / 12);
        check(&damages, ends, part);
    }
}
