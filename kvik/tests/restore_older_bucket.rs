//! A bucket written before claims were sealed still restores (`tests/golden/README.md`).

mod common;

use std::sync::Arc;

use common::block_on;
use common::durable::World;
use kvik::{Encryption, Position, RestoreMode, Store, StoreConfig, Timestamp, View};
use kvik_backup::fake::MemSink;

const KEY: Encryption = Encryption::Key([7; 32]);
const BUCKET: &[u8] = include_bytes!("golden/bucket-unsealed-claim.objects");
const STORE: &str = "01000000000000000200000000000000";
const END: Position = Position {
    generation: 1,
    sequence: 5,
};
/// The commit time of the last fact the bucket holds.
const LAST: Timestamp = Timestamp(1_767_225_603_000_000_000);

fn bucket() -> Arc<MemSink> {
    let mut rest = BUCKET;
    let mut next = || {
        let (len, tail) = rest.split_first_chunk::<4>()?;
        let (b, tail) = tail.split_at(u32::from_le_bytes(*len) as usize);
        rest = tail;
        Some(b)
    };
    let sink = MemSink::new();
    while let Some(key) = next() {
        sink.set(std::str::from_utf8(key).unwrap(), next().unwrap());
    }
    Arc::new(sink)
}

fn values(s: &Store, name: &str) -> Vec<f64> {
    let id = s.series(name).unwrap().id;
    s.reader()
        .facts(id, Timestamp(0)..Timestamp(i64::MAX), View::History)
        .unwrap()
        .map(|f| f.unwrap().number().unwrap())
        .collect()
}

#[test]
fn a_bucket_written_before_claims_were_sealed_restores_as_a_drill_and_in_full() {
    let w = World::new("older-bucket");
    let sink = bucket();
    let claim = |g: u32| format!("{STORE}/claims/{g:08x}");
    assert_eq!(sink.objects()[&claim(1)].len(), 12);
    for (mode, claimed) in [(RestoreMode::Drill, false), (RestoreMode::Full, true)] {
        let dir = format!("older-bucket/{claimed}");
        let got = block_on(Store::restore_in(&dir, sink.clone(), KEY, mode, w.env())).unwrap();
        assert_eq!((got.drill, got.restored_end), (!claimed, END));
        assert_eq!((got.source_generation, got.generation), (1, 2));
        assert_eq!(got.last_commit, Some(LAST));
        assert_eq!(
            (
                got.claims_passed_over,
                got.marker_fallback,
                got.unnamed_files
            ),
            (0, None, 0)
        );
        assert_eq!(sink.objects().contains_key(&claim(2)), claimed);
        let s = block_on(Store::open(StoreConfig::new(&dir, "Etc/UTC").env(w.env()))).unwrap();
        let ten = (0..10).map(f64::from);
        let a: Vec<f64> = ten.clone().chain((100..105).map(f64::from)).collect();
        assert_eq!(values(&s, "site/a/power"), a);
        assert_eq!(
            values(&s, "site/b/power"),
            ten.map(|x| -x).collect::<Vec<_>>()
        );
        block_on(s.shutdown()).unwrap();
    }
}
