//! A bucket written before claims were sealed still restores (`tests/golden/README.md`).

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::block_on;
use common::durable::{World, num};
use kvik::{
    CompactionConfig, Encryption, Outcome, Position, RestoreMode, Store, StoreConfig, Timestamp,
    View,
};
use kvik_backup::claim;
use kvik_backup::envelope::ChunkedXChaCha;
use kvik_backup::fake::MemSink;
use kvik_backup::keys::Keys;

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

fn id() -> [u8; 16] {
    u128::from_str_radix(STORE, 16).unwrap().to_be_bytes()
}

fn opens(object: &[u8], generation: u32) -> bool {
    let env = ChunkedXChaCha::new([7; 32], id());
    claim::open(&env, &Keys::new(id()), generation, object).is_some()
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
    let unsealed = sink.objects()[&claim(1)].clone();
    assert_eq!(unsealed.len(), 12);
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
        // The claim put now is sealed, beside the unsealed one, which stays as it is.
        assert_eq!(sink.objects()[&claim(1)], unsealed);
        assert!(!claimed || opens(&sink.objects()[&claim(2)], 2));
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

/// The store's own claim is asked for by `stat` alone (Q-13036), so one put before claims were sealed still counts.
#[test]
fn a_store_whose_own_claim_is_unsealed_attaches_and_uploads() {
    let w = World::new("older-claim");
    let sink = bucket();
    let own = format!("{STORE}/claims/00000001");
    let unsealed = sink.objects()[&own].clone();
    // The bucket as it was before its restore; a restore of it claims generation 1 again.
    for key in sink.objects().keys() {
        if key.contains("/claims/") || key.contains("/00000001") {
            sink.remove(key);
        }
    }
    let restored = Store::restore_in(&w.dir, sink.clone(), KEY, RestoreMode::Full, w.env());
    assert_eq!(block_on(restored).unwrap().generation, 1);
    sink.set(&own, &unsealed);
    let mut config = StoreConfig::new(&w.dir, "Etc/UTC")
        .env(w.env())
        .compaction(CompactionConfig::default().enabled(true));
    config.log.seal_interval = Duration::from_millis(100);
    let s = block_on(Store::open(config)).unwrap();
    let a = s.series("site/a/power").unwrap().id;
    let deadline = Instant::now() + Duration::from_secs(60);
    block_on(s.attach_backup(sink.clone(), KEY)).unwrap();
    let ack = block_on(s.emit(&[num(a, 100, 1.0)])).unwrap();
    let last = match ack.outcomes.last() {
        Some(Outcome::Recorded { position, .. }) => *position,
        other => panic!("{other:?}"),
    };
    while s.stats().backup.backed_up_through < Some(last) {
        assert!(Instant::now() < deadline, "{:?}", s.health());
        w.clock.advance(Duration::from_millis(100));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(sink.objects()[&own], unsealed);
    block_on(s.shutdown()).unwrap();
}
