//! Checks a block read makes (design section 3, block-read tier), each produced by `PartFile` on a part damaged
//! behind valid checksums, and the reads a damaged tail or a span outside a part costs.

mod files;

use files::by_block::*;
use files::*;
use kvik_tree::part::{Entry, Part, PartFile, Run, block_type};
use kvik_tree::root::PartRef;
use kvik_tree::set::{Overlay, part_ref};
use kvik_tree::{Kind, MINUTE, Refusal, encode};

/// The largest trailer block a reader accepts: 104 fixed bytes and at most 255 level records (T.11).
const TRAILER_MAX: usize = 16 + 104 + 255 * 16;

/// `bytes` with body `i` of block type `t` changed by `edit` and the part reassembled.
fn edit_block(bytes: &[u8], t: u8, edit: impl Fn(&mut Vec<u8>)) -> Vec<u8> {
    let (header, mut blocks) = split(bytes);
    edit(&mut blocks.iter_mut().find(|b| b.0 == t).unwrap().1);
    assemble(&header, &blocks)
}

/// `bytes` with directory-root record `i` changed by `edit`.
fn edit_root(bytes: &[u8], i: usize, edit: impl Fn(&mut [u8])) -> Vec<u8> {
    edit_block(bytes, block_type::DIRECTORY_ROOT, |b| {
        edit(&mut b[8 + i * 32..8 + (i + 1) * 32])
    })
}

type Edit<'a> = dyn Fn(&mut [u8]) + 'a;

fn put(x: &mut [u8], at: usize, v: u64) {
    x[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn get(x: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(x[at..at + 8].try_into().unwrap())
}

fn add32(x: &mut [u8], at: usize, d: i64) {
    let n = i64::from(u32::from_le_bytes(x[at..at + 4].try_into().unwrap())) + d;
    x[at..at + 4].copy_from_slice(&(n as u32).to_le_bytes());
}

/// Opens `b`, a damaged copy of `p`'s encoding, against `p`'s root record with `b`'s length and checksum.
fn open_damaged(p: &Part, b: &[u8]) -> Result<PartFile, kvik_tree::read::PartError> {
    let r = part_ref(p, &p.encode().unwrap());
    let r = PartRef {
        byte_len: b.len() as u64,
        ..with_crc(&r, b)
    };
    open_as(b, &r).0
}

#[test]
fn a_directory_root_record_at_or_past_the_directory_root_is_refused_at_open() {
    let p = wide_part();
    let bytes = p.encode().unwrap();
    let far = (bytes.len() as u64 + 4096) / 8 * 8;
    let b = edit_root(&bytes, 1, |x| put(x, 24, far));
    assert_eq!(b.len(), bytes.len());
    assert_eq!(refusal(open_damaged(&p, &b)), Refusal::DirectoryRoot);
}

#[test]
fn a_cursor_asked_again_after_a_damaged_block_refuses_it_again_and_skips_nothing() {
    let p = long_part();
    let mut bytes = p.encode().unwrap();
    let (f0, _) = open(&bytes);
    let recs = f0.blocks(7, 1, i64::MIN, i64::MAX).unwrap();
    assert!(recs.len() >= 3);
    let r = part_ref(&p, &bytes);
    bytes[recs[1].offset as usize + 40] ^= 0x10;
    let f = open_as(&bytes, &r).0.unwrap();
    let mut c = f.cursor(7, 1, i64::MIN, i64::MAX).unwrap();
    for _ in 0..recs[0].entries {
        c.next_entry().unwrap().unwrap();
    }
    assert_eq!(refusal(c.next_entry()), Refusal::BodyChecksum);
    assert_eq!(refusal(c.next_entry()), Refusal::BodyChecksum);
    assert_eq!(refusal(c.peek().map(|e| e.cloned())), Refusal::BodyChecksum);
}

#[test]
fn a_damaged_tail_offset_is_refused_without_reading_more_than_a_trailer() {
    let p = long_part();
    let mut bytes = p.encode().unwrap();
    let r = part_ref(&p, &bytes);
    let tail = bytes.len() - 16;
    bytes[tail..tail + 8].copy_from_slice(&64u64.to_le_bytes());
    let (f, reads) = open_as(&bytes, &r);
    assert_eq!(refusal(f), Refusal::TrailerOffset);
    let most = take(&reads).iter().map(|x| x.1).max().unwrap();
    assert!(most <= TRAILER_MAX, "open read {most} bytes at once");
}

#[test]
fn directory_root_records_that_do_not_ascend_are_refused_at_open() {
    let p = wide_part();
    let bytes = p.encode().unwrap();
    let first = split(&bytes).1;
    let root = &first
        .iter()
        .find(|b| b.0 == block_type::DIRECTORY_ROOT)
        .unwrap()
        .1;
    let key0 = root[8..8 + 24].to_vec();
    let b = edit_root(&bytes, 1, |x| {
        x[..8].copy_from_slice(&key0[..8]);
        x[8] = key0[8];
        x[16..24].copy_from_slice(&key0[16..24]);
    });
    assert_eq!(refusal(open_damaged(&p, &b)), Refusal::DirectoryRoot);
}

#[test]
fn a_tail_offset_at_another_block_is_refused_as_a_trailer_offset() {
    let p = day_part();
    let mut bytes = p.encode().unwrap();
    let r = part_ref(&p, &bytes);
    let (_, root_at, _) = *regions(&bytes).iter().find(|x| x.0 == 0x62).unwrap();
    let tail = bytes.len() - 16;
    bytes[tail..tail + 8].copy_from_slice(&root_at.to_le_bytes());
    assert_eq!(refusal(open_as(&bytes, &r).0), Refusal::TrailerOffset);
}

#[test]
fn a_trailer_block_of_another_type_is_refused_at_open() {
    let p = day_part();
    let mut bytes = p.encode().unwrap();
    let r = part_ref(&p, &bytes);
    let t = trailer_at(&bytes);
    bytes[t] = block_type::DIRECTORY;
    let crc = kvik_log::crc::crc32c(&bytes[t..t + 12]);
    bytes[t + 12..t + 16].copy_from_slice(&crc.to_le_bytes());
    assert_eq!(refusal(open_as(&bytes, &r).0), Refusal::BlockOrder);
}

#[test]
fn a_directory_root_that_does_not_end_at_the_trailer_is_refused_at_open() {
    let p = day_part();
    let (header, mut blocks) = split(&p.encode().unwrap());
    let at = blocks.len() - 1;
    blocks.insert(at, (block_type::DIRECTORY, vec![0; 8]));
    let b = assemble(&header, &blocks);
    assert_eq!(refusal(open_damaged(&p, &b)), Refusal::BlockOrder);
}

#[test]
fn an_empty_directory_root_needs_an_entry_count_of_zero_and_entries_need_a_root() {
    let p = day_part();
    let b = edit_block(&p.encode().unwrap(), block_type::TRAILER, |x| put(x, 80, 0));
    assert_eq!(refusal(open_damaged(&p, &b)), Refusal::Summary);
}

/// Directory-root and directory edits the reader finds when it first reads that directory block, each with the
/// refusal it must give.
#[test]
fn a_directory_block_that_differs_from_its_root_record_or_breaks_order_is_refused_when_read() {
    let p = long_part();
    let bytes = p.encode().unwrap();
    let (f0, _) = open(&bytes);
    let recs = f0.blocks(7, 1, i64::MIN, i64::MAX).unwrap();
    assert!(recs.len() >= 2 && recs[0].last_end - recs[0].first_start > MINUTE);
    let roots: [(&str, &Edit<'_>, Refusal); 2] = [
        ("count", &|x| add32(x, 12, 1), Refusal::DirectoryRoot),
        (
            "first key",
            &|x| put(x, 16, get(x, 16) - MINUTE as u64),
            Refusal::DirectoryRoot,
        ),
    ];
    for (name, edit, want) in roots {
        let b = edit_root(&bytes, 0, edit);
        let f = open_damaged(&p, &b).unwrap();
        assert_eq!(refusal(f.runs()), want, "{name}");
    }
    let overlap = recs[0].last_end - MINUTE;
    let records: [(&str, usize, &Edit<'_>, Refusal); 3] = [
        (
            "overlap",
            1,
            &|x| put(x, 16, overlap as u64),
            Refusal::Order,
        ),
        ("reserved 9", 0, &|x| x[9] = 1, Refusal::Reserved),
        ("reserved 44", 0, &|x| x[44] = 1, Refusal::Reserved),
    ];
    for (name, i, edit, want) in records {
        let b = edit_record(&bytes, i, edit);
        let f = open_damaged(&p, &b).unwrap();
        assert_eq!(refusal(f.runs()), want, "{name}");
    }
}

#[test]
fn a_nodes_block_longer_or_of_another_level_than_its_record_is_refused_when_read() {
    let p = long_part();
    let bytes = p.encode().unwrap();
    let b = edit_record(&bytes, 1, |x| add32(x, 40, 8));
    let f = open_damaged(&p, &b).unwrap();
    let rec = f.blocks(7, 1, i64::MIN, i64::MAX).unwrap()[1];
    assert_eq!(refusal(f.read(&rec)), Refusal::Directory);

    let p = wide_part();
    let bytes = p.encode().unwrap();
    let b = edit_record(&bytes, 5, |x| x[8] = 3);
    let f = open_damaged(&p, &b).unwrap();
    let rec = f.blocks(5, 3, i64::MIN, i64::MAX).unwrap()[0];
    assert_eq!(refusal(f.read(&rec)), Refusal::Directory);
}

#[test]
fn a_nodes_block_of_two_forms_is_refused_when_read() {
    let q = width(2);
    let counter = node(Kind::Counter, T0 + q, q, 3, 1);
    let g = encode(&counter).unwrap();
    assert!(g.len() < 0x80);
    let entry = |start, node| Entry {
        start,
        stale: false,
        as_of: pos(3, 5),
        node: Some(node),
    };
    let p = Part {
        runs: vec![Run {
            series: 1,
            level: 2,
            entries: vec![
                entry(T0, node(Kind::Counter, T0, q, 3, 2)),
                entry(T0 + q, counter),
            ],
        }],
        ..empty_part()
    };
    // The block keeps its padded length, so every offset and record stays as written.
    let b = edit_block(&p.encode().unwrap(), block_type::NODES, |x| {
        let padded = |n: usize| n.div_ceil(8);
        let c = (1..8)
            .flat_map(|n| [Kind::Gauge, Kind::State].map(|k| node(k, T0 + q, q, n, 0)))
            .map(|n| encode(&n).unwrap())
            .find(|c| c.len() < 0x80 && padded(x.len() + c.len() - g.len()) == padded(x.len()))
            .expect("a node of another form that keeps the block's padded length");
        let at = x.windows(g.len()).rposition(|w| w == g.as_slice()).unwrap();
        assert_eq!(usize::from(x[at - 1]), g.len());
        let mut v = vec![c.len() as u8];
        v.extend_from_slice(&c);
        x.splice(at - 1..at + g.len(), v);
    });
    assert_eq!(Part::decode(&b).unwrap_err().refusal, Refusal::NodeKind);
    let f = open_damaged(&p, &b).unwrap();
    let rec = f.blocks(1, 2, i64::MIN, i64::MAX).unwrap()[0];
    assert_eq!(refusal(f.read(&rec)), Refusal::NodeKind);
}

#[test]
fn an_overlay_reads_nothing_of_a_part_whose_record_cannot_hold_the_span() {
    let p = day_part();
    let bytes = p.encode().unwrap();
    let mut root = sample_root();
    let r = part_ref(&p, &bytes);
    root.parts = vec![r];
    let (f, reads) = open(&bytes);
    let files = [&f];
    take(&reads);
    let mut o = Overlay::new(&root, &files, 7, 1, r.greatest_end, r.greatest_end + DAY).unwrap();
    assert!(o.next_visible().unwrap().is_none());
    assert_eq!(take(&reads), vec![]);
    let mut o = Overlay::new(&root, &files, 7, 1, T0, T0 + DAY).unwrap();
    assert!(o.next_visible().unwrap().is_some());
}

/// `p` with 18 MiB more between its last block of type `t` and the next, every offset and length saying so, and what
/// a reader of that block does with it: the refusal, and the longest read it made.
fn with_a_long(p: &Part, t: u8) -> (Refusal, usize) {
    let (header, mut blocks) = split(&p.encode().unwrap());
    let pad = [
        (block_type::NODES, vec![0; 9 << 20]),
        (block_type::NODES, vec![0; 9 << 20]),
    ];
    let more = 2 * (16 + (9 << 20)) as u64;
    let at = |v: &[(u8, Vec<u8>)], t| v.iter().rposition(|b| b.0 == t).unwrap();
    let (root, trailer) = (at(&blocks, block_type::DIRECTORY_ROOT), blocks.len() - 1);
    let add = |b: &mut [u8], at: usize| put(b, at, get(b, at) + more);
    if t != block_type::DIRECTORY_ROOT {
        add(&mut blocks[trailer].1, 88);
    }
    if t == block_type::NODES {
        add(&mut blocks[root].1, 8 + 24);
        let d = at(&blocks, block_type::DIRECTORY);
        let last = blocks[d].1.len() - 48;
        add32(&mut blocks[d].1, last + 40, more as i64);
    }
    let after = at(&blocks, t) + 1;
    blocks.splice(after..after, pad);
    let b = assemble(&header, &blocks);
    let r = PartRef {
        byte_len: b.len() as u64,
        ..with_crc(&part_ref(p, &p.encode().unwrap()), &b)
    };
    let (f, reads) = open_as(&b, &r);
    let refused = match f {
        Err(e) => refusal::<()>(Err(e)),
        Ok(f) => {
            let mut every = p.runs.iter().map(|run| {
                let mut c = f.cursor(run.series, run.level, i64::MIN, i64::MAX)?;
                while c.next_entry()?.is_some() {}
                Ok(())
            });
            refusal(every.find(Result::is_err).expect("a read that is refused"))
        }
    };
    let longest = take(&reads).iter().map(|r| r.1).max().unwrap();
    (refused, longest)
}

#[test]
fn a_directory_longer_than_a_block_is_refused_before_it_is_read() {
    let p = day_part();
    for t in [
        block_type::DIRECTORY_ROOT,
        block_type::DIRECTORY,
        block_type::NODES,
    ] {
        let (refused, longest) = with_a_long(&p, t);
        assert_eq!(refused, Refusal::BodyLength, "{t:#x}");
        assert!(longest < 1 << 20, "{t:#x}: read {longest} bytes at once");
    }
}

#[test]
fn a_part_file_longer_or_shorter_than_its_record_is_refused_read_whole() {
    use kvik_log::fs::{Fs, MemFs, OpenMode};
    use kvik_tree::read::{PartError, read_part};
    let p = day_part();
    let bytes = p.encode().unwrap();
    let mut root = sample_root();
    root.parts = vec![part_ref(&p, &bytes)];
    let id = root.parts[0].file_id;
    let store = std::path::Path::new("s");
    let path = store
        .join(kvik_tree::write::DIR)
        .join(kvik_tree::write::part_name(root.header.generation, id));
    let fs = MemFs::new();
    let f = fs.open(&path, OpenMode::CreateNew).unwrap();
    f.write_at(&bytes, 0).unwrap();
    assert_eq!(read_part(&fs, store, &root, id).unwrap(), p);
    for len in [bytes.len() as u64 + 8, bytes.len() as u64 - 8] {
        f.set_len(len).unwrap();
        let got = read_part(&fs, store, &root, id);
        assert!(matches!(got, Err(PartError::Mismatch)), "{len}: {got:?}");
    }
}
