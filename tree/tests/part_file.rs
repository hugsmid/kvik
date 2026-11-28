//! Parts read by block (Q-2390 to Q-2392): golden parts through `PartFile`, the overlay of cursors against
//! `set::visible`, the bytes an open, a lookup and a span read, and refusals found when the damaged block is read,
//! not before.

mod files;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use files::*;
use kvik_log::fs::{FileIdentity, FsFile};
use kvik_log::header::HEADER_LEN;
use kvik_tree::part::{Class, DirRecord, Entry, Part, PartFile, Run};
use kvik_tree::read::PartError;
use kvik_tree::root::{Covered, Floor, PartRef, Root};
use kvik_tree::set::{Key, Overlay, OverlayError, Seen, SetError, part_ref, visible};
use kvik_tree::{FileError, Kind, LEVELS, MINUTE, Refusal};
use proptest::prelude::*;

/// A file in memory that records each read as `(offset, length)`.
#[derive(Debug)]
struct Counted {
    bytes: Vec<u8>,
    reads: Arc<Mutex<Vec<(u64, usize)>>>,
}

impl FsFile for Counted {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.reads.lock().unwrap().push((offset, buf.len()));
        let at = (offset as usize).min(self.bytes.len());
        let n = buf.len().min(self.bytes.len() - at);
        buf[..n].copy_from_slice(&self.bytes[at..at + n]);
        Ok(n)
    }
    fn write_at(&self, _: &[u8], _: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn sync_data(&self) -> io::Result<()> {
        Ok(())
    }
    fn sync_all(&self) -> io::Result<()> {
        Ok(())
    }
    fn set_len(&self, _: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn len(&self) -> io::Result<u64> {
        Ok(self.bytes.len() as u64)
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        Ok(true)
    }
    fn identity(&self) -> io::Result<Option<FileIdentity>> {
        Ok(None)
    }
}

type Reads = Arc<Mutex<Vec<(u64, usize)>>>;

fn open_as(bytes: &[u8], r: &PartRef) -> (Result<PartFile, PartError>, Reads) {
    let reads = Reads::default();
    let f = Counted {
        bytes: bytes.to_vec(),
        reads: reads.clone(),
    };
    (PartFile::open(Box::new(f), r), reads)
}

fn open(bytes: &[u8]) -> (PartFile, Reads) {
    let r = part_ref(&Part::decode(bytes).unwrap(), bytes);
    let (f, reads) = open_as(bytes, &r);
    (f.unwrap(), reads)
}

fn take(reads: &Reads) -> Vec<(u64, usize)> {
    std::mem::take(&mut *reads.lock().unwrap())
}

fn refusal<T: std::fmt::Debug>(r: Result<T, PartError>) -> Refusal {
    match r {
        Err(PartError::Decode(FileError { refusal, .. })) => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

fn trailer_at(bytes: &[u8]) -> usize {
    let tail = bytes.len() - 16;
    u64::from_le_bytes(bytes[tail..tail + 8].try_into().unwrap()) as usize
}

/// `r` with the `file_crc32c` that `bytes`' trailer now holds.
fn with_crc(r: &PartRef, bytes: &[u8]) -> PartRef {
    let at = trailer_at(bytes) + 16 + 96;
    PartRef {
        file_crc32c: u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()),
        ..*r
    }
}

/// Every entry of a part read through its cursors, as runs.
fn runs_of(f: &PartFile) -> Vec<Run> {
    f.runs()
        .unwrap()
        .into_iter()
        .map(|(series, level)| {
            let mut c = f.cursor(series, level, i64::MIN, i64::MAX).unwrap();
            let mut entries = Vec::new();
            while let Some(e) = c.next_entry().unwrap() {
                entries.push(e);
            }
            Run {
                series,
                level,
                entries,
            }
        })
        .collect()
}

fn golden(name: &str) -> Vec<u8> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    std::fs::read(p).unwrap()
}

#[test]
fn golden_parts_read_through_part_file_equal_their_decoding() {
    for name in ["part-day.kvt", "part-empty.kvt"] {
        let bytes = golden(name);
        let part = Part::decode(&bytes).unwrap();
        let (f, _) = open(&bytes);
        assert_eq!(f.header(), &part.header, "{name}");
        assert_eq!(
            (f.seq(), f.class(), f.period(), f.through(), f.levels()),
            (
                part.seq,
                part.class,
                (part.period_start, part.period_len),
                part.through,
                &part.levels[..]
            ),
            "{name}"
        );
        assert_eq!(runs_of(&f), part.runs, "{name}");
        for run in &part.runs {
            for e in &run.entries {
                let got = f.entry(run.series, run.level, e.start).unwrap();
                assert_eq!(got.as_ref(), Some(e), "{name}");
            }
            let last = run.entries.last().unwrap();
            let past = last.start + width(run.level);
            assert_eq!(f.entry(run.series, run.level, past).unwrap(), None);
        }
    }
}

#[test]
fn the_golden_newer_major_part_is_a_version_refusal_at_open() {
    let bytes = golden("part-newer-major.kvt");
    let ok = empty_part().encode().unwrap();
    let r = part_ref(&empty_part(), &ok);
    let (f, _) = open_as(&bytes, &with_crc(&r, &bytes));
    assert_eq!(refusal(f), Refusal::NewerMajor);
}

/// A part of many one-entry series: one nodes block each, so the directory takes two blocks.
fn wide_part() -> Part {
    let q = width(2);
    Part {
        header: part_header(7),
        seq: 4,
        class: Class::Delta,
        period_start: T0,
        period_len: DAY as u64,
        through: pos(3, 50),
        levels: LEVELS.to_vec(),
        runs: (0..1_500u64)
            .map(|s| Run {
                series: s,
                level: 2,
                entries: vec![Entry {
                    start: T0 + (s as i64 % 96) * q,
                    stale: false,
                    as_of: pos(3, s),
                    node: Some(node(Kind::Gauge, T0 + (s as i64 % 96) * q, q, 2, s as u32)),
                }],
            })
            .collect(),
    }
}

/// `day_part` with its long minute run of series 7 first.
fn long_part() -> Part {
    let p = day_part();
    assert_eq!((p.runs[0].series, p.runs[0].level), (7, 1));
    p
}

fn regions(bytes: &[u8]) -> Vec<(u8, u64, u64)> {
    let mut at = HEADER_LEN as u64;
    let end = bytes.len() as u64 - 16;
    let mut out = Vec::new();
    while at < end {
        let len = u32::from_le_bytes(bytes[at as usize + 4..at as usize + 8].try_into().unwrap());
        let next = at + 16 + u64::from(len).div_ceil(8) * 8;
        out.push((bytes[at as usize], at, next));
        at = next;
    }
    out
}

fn spans(reads: &[(u64, usize)]) -> BTreeSet<(u64, u64)> {
    reads.iter().map(|&(o, n)| (o, o + n as u64)).collect()
}

#[test]
fn opening_a_part_reads_only_its_header_tail_trailer_and_directory_root() {
    for p in [day_part(), long_part(), wide_part(), empty_part()] {
        let bytes = p.encode().unwrap();
        let rs = regions(&bytes);
        let (_, root_at, _) = *rs.iter().find(|r| r.0 == 0x62).unwrap();
        let t = trailer_at(&bytes) as u64;
        let len = bytes.len() as u64;
        let (_, reads) = open(&bytes);
        let want: BTreeSet<(u64, u64)> = [
            (0, HEADER_LEN as u64),
            (len - 16, len),
            (t, len - 16),
            (root_at, t),
        ]
        .into();
        assert_eq!(spans(&take(&reads)), want);
    }
}

#[test]
fn a_lookup_reads_one_directory_block_and_the_one_nodes_block_that_holds_the_key() {
    let p = wide_part();
    let bytes = p.encode().unwrap();
    let rs = regions(&bytes);
    let dirs: Vec<(u64, u64)> = rs
        .iter()
        .filter(|r| r.0 == 0x61)
        .map(|r| (r.1, r.2))
        .collect();
    assert_eq!(dirs.len(), 2);
    let nodes: Vec<(u64, u64)> = rs
        .iter()
        .filter(|r| r.0 == 0x60)
        .map(|r| (r.1, r.2))
        .collect();
    let (f, reads) = open(&bytes);
    take(&reads);
    let mut loaded = [false; 2];
    for s in [0u64, 700, 1_364, 1_365, 1_499] {
        let run = &p.runs[s as usize];
        let got = f.entry(s, 2, run.entries[0].start).unwrap();
        assert_eq!(got.as_ref(), Some(&run.entries[0]));
        let d = usize::from(s >= 1_365);
        let mut want: BTreeSet<(u64, u64)> = [nodes[s as usize]].into();
        if !std::mem::replace(&mut loaded[d], true) {
            want.insert(dirs[d]);
        }
        assert_eq!(spans(&take(&reads)), want, "series {s}");
    }
    assert_eq!(f.entry(5, 2, T0).unwrap(), None);
    assert!(
        take(&reads)
            .iter()
            .all(|&(o, _)| dirs.iter().any(|d| d.0 == o))
    );
}

#[test]
fn a_span_read_reads_exactly_the_nodes_blocks_whose_records_meet_the_span() {
    let p = long_part();
    let bytes = p.encode().unwrap();
    let (f, reads) = open(&bytes);
    let all = f.blocks(7, 1, i64::MIN, i64::MAX).unwrap();
    assert!(all.len() >= 2, "the minute run takes several blocks");
    assert_eq!(all.iter().map(|r| r.entries).sum::<u32>(), 1_440);
    let run = &p.runs[0];
    let cut = all[1].first_start;
    for (from, to) in [
        (T0, T0 + MINUTE),
        (cut - MINUTE, cut + MINUTE),
        (cut, T0 + DAY),
        (cut - 1, cut),
        (T0 + 600 * MINUTE + 7, T0 + 601 * MINUTE),
        (T0 - DAY, T0),
    ] {
        take(&reads);
        let mut c = f.cursor(7, 1, from, to).unwrap();
        let mut got = Vec::new();
        while let Some(e) = c.next_entry().unwrap() {
            got.push(e);
        }
        let want: Vec<Entry> = run
            .entries
            .iter()
            .filter(|e| e.start < to && e.start + MINUTE > from)
            .cloned()
            .collect();
        assert_eq!(got, want, "[{from}, {to})");
        let meets: BTreeSet<(u64, u64)> = all
            .iter()
            .filter(|r| r.first_start < to && from < r.last_end)
            .map(|r| (r.offset, r.offset + u64::from(r.len)))
            .collect();
        let nodes: BTreeSet<(u64, u64)> = spans(&take(&reads))
            .into_iter()
            .filter(|s| all.iter().any(|r| r.offset == s.0))
            .collect();
        assert_eq!(nodes, meets, "[{from}, {to})");
    }
}

#[test]
fn a_damaged_nodes_block_is_refused_when_read_and_the_other_blocks_still_read() {
    let p = long_part();
    let mut bytes = p.encode().unwrap();
    let (f0, _) = open(&bytes);
    let recs = f0.blocks(7, 1, i64::MIN, i64::MAX).unwrap();
    let r = part_ref(&p, &bytes);
    bytes[recs[1].offset as usize + 40] ^= 0x10;
    assert_eq!(
        Part::decode(&bytes).unwrap_err().refusal,
        Refusal::FileChecksum
    );
    let (f, _) = open_as(&bytes, &r);
    let f = f.unwrap();
    assert_eq!(refusal(f.read(&recs[1])), Refusal::BodyChecksum);
    assert_eq!(
        f.read(&recs[0]).unwrap().entries.len(),
        recs[0].entries as usize
    );
    for run in &p.runs[1..] {
        let mut c = f.cursor(run.series, run.level, i64::MIN, i64::MAX).unwrap();
        for e in &run.entries {
            assert_eq!(c.next_entry().unwrap().as_ref(), Some(e));
        }
    }
    assert_eq!(
        f.entry(7, 1, T0).unwrap().as_ref(),
        Some(&p.runs[0].entries[0])
    );
}

#[test]
fn a_damaged_directory_block_is_refused_when_first_read_not_at_open() {
    let p = wide_part();
    let mut bytes = p.encode().unwrap();
    let r = part_ref(&p, &bytes);
    let dir2 = regions(&bytes)
        .into_iter()
        .filter(|x| x.0 == 0x61)
        .nth(1)
        .unwrap();
    bytes[dir2.1 as usize + 30] ^= 1;
    let (f, _) = open_as(&bytes, &r);
    let f = f.unwrap();
    assert!(f.entry(3, 2, T0 + 3 * width(2)).unwrap().is_some());
    assert_eq!(refusal(f.entry(1_400, 2, T0)), Refusal::BodyChecksum);
    assert_eq!(refusal(f.runs()), Refusal::BodyChecksum);
}

#[test]
fn a_part_that_differs_from_its_root_record_is_refused_at_open() {
    let p = day_part();
    let bytes = p.encode().unwrap();
    let r = part_ref(&p, &bytes);
    let bad = [
        PartRef {
            seq: r.seq + 1,
            ..r
        },
        PartRef {
            file_id: r.file_id + 1,
            ..r
        },
        PartRef {
            file_crc32c: !r.file_crc32c,
            ..r
        },
        PartRef {
            byte_len: r.byte_len + 8,
            ..r
        },
        PartRef {
            class: Class::Rebuilt,
            ..r
        },
        PartRef {
            period_len: r.period_len * 2,
            ..r
        },
        PartRef {
            least_start: r.least_start + MINUTE,
            ..r
        },
        PartRef {
            greatest_end: r.greatest_end - MINUTE,
            ..r
        },
        PartRef {
            least_series: r.least_series + 1,
            ..r
        },
        PartRef {
            greatest_series: r.greatest_series + 1,
            ..r
        },
    ];
    for b in bad {
        let (f, _) = open_as(&bytes, &b);
        assert!(matches!(f, Err(PartError::Mismatch)), "{b:?}");
    }
    let (f, _) = open_as(
        &bytes[..bytes.len() - 8],
        &PartRef {
            byte_len: r.byte_len - 8,
            ..r
        },
    );
    assert_eq!(refusal(f), Refusal::EndMarker);
    let mut t = bytes.clone();
    t[trailer_at(&bytes) + 20] ^= 1;
    let (f, _) = open_as(&t, &r);
    assert_eq!(refusal(f), Refusal::BodyChecksum);
    let mut h = bytes.clone();
    h[4] = 19;
    kvik_tree::fuzz::reframe(&mut h);
    let (f, _) = open_as(&h, &with_crc(&r, &h));
    assert_eq!(refusal(f), Refusal::Kind);
}

#[test]
fn a_whole_file_checksum_that_fails_is_left_to_the_verifier() {
    let p = day_part();
    let mut bytes = p.encode().unwrap();
    let t = trailer_at(&bytes);
    bytes[t + 16 + 96] ^= 1;
    let body_len = u32::from_le_bytes(bytes[t + 4..t + 8].try_into().unwrap()) as usize;
    let crc = kvik_log::crc::crc32c(&bytes[t + 16..t + 16 + body_len]);
    bytes[t + 8..t + 12].copy_from_slice(&crc.to_le_bytes());
    let crc = kvik_log::crc::crc32c(&bytes[t..t + 12]);
    bytes[t + 12..t + 16].copy_from_slice(&crc.to_le_bytes());
    assert_eq!(
        Part::decode(&bytes).unwrap_err().refusal,
        Refusal::FileChecksum
    );
    let r = with_crc(&part_ref(&p, &p.encode().unwrap()), &bytes);
    let (f, _) = open_as(&bytes, &r);
    assert_eq!(runs_of(&f.unwrap()), p.runs);
}

/// `bytes` with directory record `i` of the first directory block changed by `edit` and the part reassembled.
fn edit_record(bytes: &[u8], i: usize, edit: impl Fn(&mut [u8])) -> Vec<u8> {
    let (header, mut blocks) = split(bytes);
    let d = blocks.iter_mut().find(|b| b.0 == 0x61).unwrap();
    edit(&mut d.1[8 + i * 48..8 + (i + 1) * 48]);
    assemble(&header, &blocks)
}

#[test]
fn a_nodes_block_that_differs_from_its_directory_record_is_refused_when_read() {
    let p = long_part();
    let bytes = p.encode().unwrap();
    let r = part_ref(&p, &bytes);
    let (f0, _) = open(&bytes);
    let recs = f0.blocks(7, 1, i64::MIN, i64::MAX).unwrap();
    let all: Vec<DirRecord> = f0
        .runs()
        .unwrap()
        .iter()
        .flat_map(|&(s, l)| f0.blocks(s, l, i64::MIN, i64::MAX).unwrap())
        .collect();
    let i = all.iter().position(|x| *x == recs[1]).unwrap();
    let count = |x: &mut [u8]| {
        let n = u32::from_le_bytes(x[12..16].try_into().unwrap()) - 1;
        x[12..16].copy_from_slice(&n.to_le_bytes());
    };
    let last_end = |x: &mut [u8]| {
        let e = i64::from_le_bytes(x[24..32].try_into().unwrap()) - MINUTE;
        x[24..32].copy_from_slice(&e.to_le_bytes());
    };
    for edit in [&count as &dyn Fn(&mut [u8]), &last_end] {
        let b = edit_record(&bytes, i, edit);
        let (f, _) = open_as(&b, &with_crc(&r, &b));
        let f = f.unwrap();
        let rec = f.blocks(7, 1, i64::MIN, i64::MAX).unwrap()[1];
        assert_eq!(refusal(f.read(&rec)), Refusal::Directory);
        assert_eq!(f.read(&recs[0]).unwrap().record, recs[0]);
    }
    let level = |x: &mut [u8]| x[8] = 9;
    let b = edit_record(&bytes, i, level);
    let (f, _) = open_as(&b, &with_crc(&r, &b));
    assert_eq!(refusal(f.unwrap().runs()), Refusal::UnknownLevel);
    let swap = |x: &mut [u8]| {
        let s = i64::from_le_bytes(x[16..24].try_into().unwrap()) - DAY;
        x[16..24].copy_from_slice(&s.to_le_bytes());
    };
    let b = edit_record(&bytes, i, swap);
    let (f, _) = open_as(&b, &with_crc(&r, &b));
    assert_eq!(refusal(f.unwrap().runs()), Refusal::OutsidePeriod);
}

#[test]
fn a_decoded_block_weighs_twice_its_length_and_330_bytes_an_entry() {
    let p = long_part();
    let bytes = p.encode().unwrap();
    let (f, _) = open(&bytes);
    let rec = f.blocks(7, 1, i64::MIN, i64::MAX).unwrap()[0];
    let b = f.read(&rec).unwrap();
    assert_eq!(
        b.weight(),
        2 * rec.len as usize + 330 * rec.entries as usize
    );
}

// Generated roots and parts, as `tests/set.rs` builds them, with a long run in some parts.

fn kind_of(series: u64) -> Kind {
    [Kind::Gauge, Kind::Counter, Kind::State][(series % 3) as usize]
}

type GenEntry = (u64, u8, i64, u8, u32);

fn entry_of(&(series, level, idx, form, seed): &GenEntry) -> (u64, u8, Entry) {
    let w = width(level);
    let start = T0 + idx.rem_euclid(DAY / w) * w;
    let n = || Some(node(kind_of(series), start, w, 1 + seed % 4, seed));
    let (stale, node) = match form % 8 {
        0..5 => (false, n()),
        5 => (false, None),
        6 => (true, None),
        _ => (true, n()),
    };
    let as_of = pos(3, u64::from(seed % 500));
    (
        series,
        level,
        Entry {
            start,
            stale,
            as_of,
            node,
        },
    )
}

fn part_of(file_id: u64, seq: u64, entries: &[GenEntry], long: Option<u32>) -> Part {
    let mut by: BTreeMap<(u64, u8), BTreeMap<i64, Entry>> = BTreeMap::new();
    for g in entries {
        let (s, l, e) = entry_of(g);
        by.entry((s, l)).or_default().insert(e.start, e);
    }
    if let Some(seed) = long {
        let m = by.entry((3, 1)).or_default();
        for e in minute_run(3).entries.into_iter().filter(|e| {
            let i = ((e.start - T0) / MINUTE) as u32;
            !(i ^ seed).is_multiple_of(7)
        }) {
            m.insert(e.start, e);
        }
    }
    Part {
        header: part_header(file_id),
        seq,
        class: Class::Delta,
        period_start: T0,
        period_len: DAY as u64,
        through: pos(3, seq * 10),
        levels: LEVELS.to_vec(),
        runs: by
            .into_iter()
            .map(|((series, level), e)| Run {
                series,
                level,
                entries: e.into_values().collect(),
            })
            .collect(),
    }
}

#[derive(Clone, Debug)]
struct World {
    root: Root,
    parts: Vec<Part>,
}

fn world() -> impl Strategy<Value = World> {
    let entry = (
        1u64..4,
        prop_oneof![1 => 1u8..5, 2 => Just(2u8)],
        0i64..12,
        any::<u8>(),
        any::<u32>(),
    );
    let long = prop::option::weighted(0.2, any::<u32>());
    let part = (
        1u64..9,
        any::<bool>(),
        prop::collection::vec(entry, 0..20),
        long,
    );
    let floor = prop::option::of((0u64..9, prop::bool::weighted(0.2)));
    (
        prop::collection::vec(part, 1..7),
        0u64..4,
        prop::collection::vec(floor, 3),
        prop::collection::vec(
            prop_oneof![
                Just(None),
                Just(Some((0, 1_440))),
                (0i64..8, 1i64..9).prop_map(Some)
            ],
            4,
        ),
    )
        .prop_map(|(ps, global, floors, cov)| {
            let parts: Vec<Part> = ps
                .iter()
                .enumerate()
                .map(|(i, (seq, _, e, long))| part_of(10 + i as u64, *seq, e, *long))
                .collect();
            let mut root = sample_root();
            root.parts = parts
                .iter()
                .zip(&ps)
                .enumerate()
                .filter(|(i, (_, p))| *i == 0 || !p.1)
                .map(|(_, (p, _))| part_ref(p, &p.encode().unwrap()))
                .collect();
            root.floor = global;
            root.floors = floors
                .iter()
                .enumerate()
                .filter_map(|(i, f)| {
                    f.map(|(seq, rebuilding)| Floor {
                        series: i as u64 + 1,
                        seq,
                        rebuilding,
                    })
                })
                .collect();
            root.covered = cov
                .iter()
                .zip(LEVELS)
                .filter_map(|(c, l)| {
                    c.map(|(a, n)| {
                        let k = DAY / l.width;
                        let a = a.min(k - 1);
                        Covered {
                            level: l.id,
                            from: T0 + a * l.width,
                            to: T0 + (a + n).min(k) * l.width,
                        }
                    })
                })
                .collect();
            World { root, parts }
        })
}

fn files_of(parts: &[Part]) -> Vec<PartFile> {
    parts.iter().map(|p| open(&p.encode().unwrap()).0).collect()
}

fn set_error(e: OverlayError) -> SetError {
    match e {
        OverlayError::Set(s) => s,
        OverlayError::Part { file_id, source } => panic!("part {file_id}: {source}"),
    }
}

/// `visible(R)` from overlays of every `(series, level)` any part holds, ascending.
fn overlaid(root: &Root, files: &[PartFile]) -> Result<BTreeMap<Key, Seen>, SetError> {
    let refs: Vec<&PartFile> = files.iter().collect();
    let pairs: BTreeSet<(u64, u8)> = files.iter().flat_map(|f| f.runs().unwrap()).collect();
    let mut out = BTreeMap::new();
    for (s, l) in pairs {
        let mut o = Overlay::new(root, &refs, s, l, i64::MIN, i64::MAX).map_err(set_error)?;
        while let Some(w) = o.next_visible().map_err(set_error)? {
            let seen = Seen {
                as_of: w.entry.as_of,
                stale: w.entry.stale,
                node: w.entry.node,
            };
            out.insert((s, l, w.start), seen);
        }
    }
    Ok(out)
}

proptest! {
    #[test]
    fn overlays_of_cursors_and_lookups_give_exactly_visible(w in world()) {
        let files = files_of(&w.parts);
        let want = visible(&w.root, &w.parts);
        prop_assert_eq!(overlaid(&w.root, &files), want.clone());
        let Ok(want) = want else { return Ok(()) };
        let refs: Vec<&PartFile> = files.iter().collect();
        for (&(s, l, start), seen) in &want {
            let mut o = Overlay::new(&w.root, &refs, s, l, start, start + 1).unwrap();
            let got = o.next_visible().unwrap().unwrap();
            prop_assert_eq!((got.start, &got.entry.node, got.entry.as_of), (start, &seen.node, seen.as_of));
            prop_assert!(o.next_visible().unwrap().is_none());
        }
    }
}

#[test]
fn an_overlay_needs_every_listed_part_that_may_hold_the_span_and_no_other() {
    let p = day_part();
    let mut root = sample_root();
    root.parts = vec![part_ref(&p, &p.encode().unwrap())];
    let none: [&PartFile; 0] = [];
    let e = Overlay::new(&root, &none, 7, 1, i64::MIN, i64::MAX).unwrap_err();
    assert_eq!(set_error(e), SetError::Missing(p.header.file_id));
    assert!(Overlay::new(&root, &none, 1, 1, i64::MIN, i64::MAX).is_ok());
}
