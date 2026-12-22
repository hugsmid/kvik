//! Lookups that choose their segments by the summary of the sealed segments, against the walk over every index.

use super::lookup_properties::World;
use super::*;
use crate::block::{block_type, encode_block, read_block};
use crate::body::{END_MARKER_LEN, IndexRecord, SegmentIndex, Trailer, decode_end_marker};

const NONE: fn(u64, u64, u64) -> bool = |_, _, _| false;

fn all_of(series_id: u32) -> Wanted {
    Wanted {
        series_id,
        from: i64::MIN,
        to: i64::MAX,
    }
}

/// A world of `sealed` sealed segments, each fact of series 0 to 3 in turn at times 0 to 49.
fn sealed_world(sealed: usize) -> World {
    let mut w = World::new();
    while w.sealed().len() < sealed {
        w.call(1);
    }
    w
}

/// Rewrites the index records of sealed segment `n` in place, its checksums valid.
fn rewrite_index(w: &World, n: SegmentName, edit: impl FnOnce(&mut Vec<IndexRecord>)) {
    let bytes = w.fs.read(&w.path(n)).unwrap();
    let at = decode_end_marker(&bytes[bytes.len() - END_MARKER_LEN..]).unwrap();
    let trailer = read_block(&bytes, at, bytes.len() as u64).unwrap();
    let trailer = Trailer::decode(trailer.body).unwrap();
    let block = read_block(&bytes, trailer.index_offset, at).unwrap();
    let mut index = SegmentIndex::decode(block.body).unwrap();
    edit(&mut index.records);
    let mut out = Vec::new();
    encode_block(block_type::SEGMENT_INDEX, 1, &index.encode(), &mut out).unwrap();
    assert_eq!(out.len() as u64, block.header.block_len());
    w.fs.poke(&w.path(n), trailer.index_offset as usize, &out);
}

/// Q-12826, Q-12939: neither the summary, the walk nor a listed read takes an exclusion from such an index.
#[test]
fn an_untrusted_index_leaves_its_segment_read_for_every_range() {
    let edits: [fn(&mut Vec<IndexRecord>); 2] = [
        |r| r.swap(0, 1),
        // It still meets the range that holds the segment's facts.
        |r| {
            for r in r {
                (r.min_t, r.max_t) = (r.max_t, r.min_t);
            }
        },
    ];
    for edit in edits {
        let mut w = sealed_world(3);
        let none = [Wanted {
            from: 100,
            to: 200,
            ..all_of(1)
        }];
        let read = |r: &mut LogReader, wanted: &[Wanted]| {
            let got = r.lookup(wanted, &NONE).unwrap();
            assert_eq!(got.complete, [true]);
            (got.segments_read, got.segments_listed, got.facts)
        };
        let (reads, _, _) = read(&mut w.reader(), &none);
        let (_, listed, facts) = read(&mut w.reader(), &[all_of(1)]);
        rewrite_index(&w, w.sealed()[1], edit);
        let mut r = w.reader();
        for _ in 0..2 {
            assert_eq!(read(&mut r, &none), (reads + 1, 0, vec![]));
            let got = read(&mut r, &[all_of(1)]);
            assert_eq!((got.1, &got.2), (listed - 1, &facts));
        }
    }
}
