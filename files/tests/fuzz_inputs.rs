//! The fuzz entry point (`fuzz/`) run on stable over random bytes, the golden files and mutations of both, so the
//! code path of the fuzz target is exercised in CI.

mod support;

use std::fs;
use std::path::PathBuf;

use kvik_files::fuzz::{cold_records, decode_all};
use kvik_files::record::{Record, record_type};
use proptest::prelude::*;
use support::*;

fn golden() -> Vec<Vec<u8>> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "manifest"))
        .collect();
    files.sort();
    files.into_iter().map(|p| fs::read(p).unwrap()).collect()
}

#[test]
fn every_golden_file_and_every_prefix_of_one() {
    for g in golden() {
        for n in 0..=g.len() {
            decode_all(&g[..n]);
        }
        cold_records(&g);
    }
}

proptest! {
    #[test]
    fn cold_records_over_random_steps(data in proptest::collection::vec(any::<u8>(), 0..128)) {
        cold_records(&data);
    }

    #[test]
    fn random_bytes(data in proptest::collection::vec(any::<u8>(), 0..512)) {
        decode_all(&data);
    }

    #[test]
    fn mutated_golden_files(i in any::<prop::sample::Index>(), edits in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..6)) {
        let g = golden();
        let mut b = g[i.index(g.len())].clone();
        for (at, v) in edits {
            let n = b.len();
            b[at.index(n)] = v;
        }
        decode_all(&b);
    }

    #[test]
    fn mutated_generated_manifests(h in history(), edits in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..4), cut in any::<prop::sample::Index>()) {
        let mut b = manifest_bytes(&h.records);
        for (at, v) in edits {
            let n = b.len();
            b[at.index(n)] = v;
        }
        let n = b.len();
        b.truncate(64 + cut.index(n - 63));
        decode_all(&b);
    }
}

/// An empty record whose two ignorable fields are read out of id order (Q-12966).
#[test]
fn ignorable_fields_out_of_id_order_round_trip_in_id_order() {
    let mut body = vec![0u8; 24];
    body[0] = 1;
    body.extend_from_slice(&[0x02, 0x80, 1, 0, 7, 0, 0, 0]);
    body.extend_from_slice(&[0x01, 0x80, 0, 0]);
    decode_all(&body);
    let r = Record::decode(record_type::EMPTY, false, &body).unwrap();
    assert_eq!(r.ignorable, [(0x8001, vec![]), (0x8002, vec![7])]);
}

#[test]
fn restore_file_loss_golden_with_field_3_renamed_101_round_trips_as_an_unknown_type() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/restore-file-loss.manifest");
    let mut b = fs::read(path).unwrap();
    b[26] = 129;
    b[192] = 101;
    decode_all(&b);
}

#[test]
fn restore_file_loss_golden_with_field_3_renamed_259_keeps_the_unknown_type_field_order() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/restore-file-loss.manifest");
    let mut b = fs::read(path).unwrap();
    b[26] = 129;
    b[193] = 1;
    decode_all(&b);
}
