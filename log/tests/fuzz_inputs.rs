//! The fuzz entry point (`fuzz/`) run on stable over random bytes, the golden files and mutations of both, so the
//! code path of the fuzz target is exercised in CI.

mod support;

use std::fs;
use std::path::PathBuf;

use kvik_log::fuzz::decode_all;
use proptest::prelude::*;
use support::*;

fn golden() -> Vec<Vec<u8>> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x != "md"))
        .collect();
    files.sort();
    files.into_iter().map(|p| fs::read(p).unwrap()).collect()
}

/// A seed: a golden file, or a small generated segment (sealed or not).
fn seed(i: usize) -> Vec<u8> {
    let g = golden();
    if i % (g.len() + 2) < g.len() {
        return g[i % (g.len() + 2)].clone();
    }
    let (mut s, _) = segment(ID, 1_024, 1, &three_batches());
    if i.is_multiple_of(2) {
        let end = s.write_seal_blocks(vec![]).unwrap();
        s.set_len(end);
    }
    s.into_bytes()
}

#[test]
fn every_golden_file_and_every_prefix_of_one() {
    for g in golden() {
        decode_all(&g);
    }
    let sealed =
        fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/sealed.kvl"))
            .unwrap();
    for k in 0..=sealed.len() {
        decode_all(&sealed[..k]);
    }
}

proptest! {
    #[test]
    fn random_bytes(data in prop::collection::vec(any::<u8>(), 0..4_096)) {
        decode_all(&data);
    }

    #[test]
    fn mutated_seeds(
        which in any::<usize>(),
        edits in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..8),
        cut in prop::option::of(any::<prop::sample::Index>()),
    ) {
        let mut data = seed(which);
        for (at, v) in edits {
            let i = at.index(data.len());
            data[i] = v;
        }
        if let Some(c) = cut {
            data.truncate(c.index(data.len() + 1));
        }
        decode_all(&data);
    }

    #[test]
    fn spliced_seeds(a in any::<usize>(), b in any::<usize>(), at in any::<prop::sample::Index>()) {
        // The start of one file followed by the rest of another: valid structures at unexpected offsets.
        let (x, y) = (seed(a), seed(b));
        let i = at.index(x.len().min(y.len()) + 1);
        let mut data = x[..i].to_vec();
        data.extend_from_slice(&y[i..]);
        decode_all(&data);
    }
}

fn derived_seeds() -> Vec<Vec<u8>> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden-derived");
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x != "md"))
        .collect();
    files.sort();
    files.into_iter().map(|p| fs::read(p).unwrap()).collect()
}

#[test]
fn every_derived_golden_file_and_every_prefix_of_one() {
    for g in derived_seeds() {
        for k in 0..=g.len() {
            kvik_log::fuzz::decode_derived(&g[..k]);
        }
    }
}

proptest! {
    #[test]
    fn mutated_derived_files(
        which in any::<prop::sample::Index>(),
        edits in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..8),
        fix_crc in any::<bool>(),
    ) {
        let seeds = derived_seeds();
        let mut data = seeds[which.index(seeds.len())].clone();
        for (at, v) in edits {
            let i = at.index(data.len());
            data[i] = v;
        }
        // With the checksums made right again, the edits reach the body checks.
        if fix_crc && data.len() >= 80 {
            let crc = |b: &[u8]| kvik_log::crc::crc32c(b).to_le_bytes();
            let h = crc(&data[..60]);
            data[60..64].copy_from_slice(&h);
            let len = u32::from_le_bytes(data[68..72].try_into().unwrap()) as usize;
            if let Some(body) = data.get(80..80 + len) {
                let b = crc(body);
                data[72..76].copy_from_slice(&b);
            }
            let bh = crc(&data[64..76]);
            data[76..80].copy_from_slice(&bh);
        }
        kvik_log::fuzz::decode_derived(&data);
    }
}

/// Block bodies for `decode_control`: a store descriptor's fields, a cursor with a latch, a reset point and a gate
/// cursor, and the checkpoint vector of `format.md` A.15.
fn control_seeds() -> Vec<Vec<u8>> {
    let hex = |s: &str| -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    };
    vec![
        hex("0100 0700 4574632f55544300 0200 0500 3230323661000000 0180 0300 312e3000"),
        hex("000000000c00000000000000 00000000 0100 0100 63000000 0200 2800 01000000 000000000100000000000000
             000000000200000000000000 03000000 0000000000804640 0300 0c00 000000000300000000000000 0400 2000
             01010000 000000000c00000000000000 581b000000000000 04000000 09000000"),
        hex("000000001400000000000000 8813000000000000 01000000 01000000 00000000 04000000 09000000
             01000000000000000c000000000000000000000000000000 0400000009000000 0000 01 02 9411000000000000 00
             a00f000000000000 00 00 09000000 07 a00f000000000000 a00f000000000000 000000001200000000000000
             010000000000804640"),
    ]
}

#[test]
fn control_seeds_decode_and_every_prefix_of_one_is_judged() {
    use kvik_log::cursor;
    use kvik_log::header::{FileHeader, kind};
    let s = control_seeds();
    let file = |k: u8, t: u8, body: &[u8]| {
        let mut f = FileHeader::new(k, 0, 0, 0, ID.store_id).encode().to_vec();
        kvik_log::block::encode_block(t, 0, body, &mut f).unwrap();
        f
    };
    assert!(kvik_log::store::StoreDescriptor::decode(&file(kind::STORE, 0x01, &s[0])).is_ok());
    let c = cursor::decode(&file(kind::CURSOR, 0x30, &s[1]), &ID.store_id).unwrap();
    assert!(c.state.gate.is_some() && c.state.reset.is_some() && c.state.latches.len() == 1);
    let latch = &c.state.latches[0];
    assert_eq!((latch.incarnation.sequence, latch.emitted.sequence), (1, 2));
    assert!(cursor::decode_checkpoint(&s[2]).is_some());
    for b in &s {
        for k in 0..=b.len() {
            kvik_log::fuzz::decode_control(&b[..k]);
        }
    }
}

proptest! {
    #[test]
    fn mutated_control_bodies(
        which in any::<prop::sample::Index>(),
        edits in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..8),
    ) {
        let seeds = control_seeds();
        let mut data = seeds[which.index(seeds.len())].clone();
        for (at, v) in edits {
            let i = at.index(data.len());
            data[i] = v;
        }
        kvik_log::fuzz::decode_control(&data);
    }
}
