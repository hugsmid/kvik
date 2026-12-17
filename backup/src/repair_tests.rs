use std::time::Duration;

use kvik_files::catalogue::Tier;
use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::restore::RestoredFile;
use kvik_files::tier::DeepCopy;
use sha2::{Digest, Sha256};

use super::*;
use crate::envelope::Envelope;
use crate::fake::{MemSink, SinkFault, TestEnvelope, block_on};

const MIN: Duration = Duration::from_secs(60);
const STORE: [u8; 16] = [7; 16];

fn judge() -> Judge {
    Judge {
        lost_tries: 3,
        lost_over: 10 * MIN,
        retry_first: Duration::from_secs(1),
        retry_max: Duration::from_secs(120),
    }
}

fn sha(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

struct Rig {
    source: SinkSource<std::sync::Arc<MemSink>, TestEnvelope>,
    sink: std::sync::Arc<MemSink>,
    file: RestoredFile,
    key: String,
    plain: Vec<u8>,
}

fn rig() -> Rig {
    let plain = b"a sealed segment's bytes".to_vec();
    let description = FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        generation: 1,
        file_id: 4,
        range: None,
        hash: sha(&plain),
        inputs: Vec::new(),
    };
    let keys = Keys::new(STORE);
    let key = keys.file(&description);
    let env = TestEnvelope::new([1; 32]);
    let sealed = env.seal(&key, &plain).unwrap();
    let sink = std::sync::Arc::new(MemSink::new());
    sink.set(&key, &sealed);
    sink.set(&keys.store(), b"descriptor");
    let file = RestoredFile {
        description,
        tier: Tier::Hot,
        copy: DeepCopy {
            size: sealed.len() as u64,
            sha256: sha(&sealed),
        },
    };
    Rig {
        source: SinkSource::new(sink.clone(), env, STORE, judge()),
        sink,
        file,
        key,
        plain,
    }
}

impl Rig {
    fn at(&self, state: &mut FetchState, now: Duration) -> Fetched {
        block_on(self.source.fetch(&self.file, state, now))
    }
}

#[test]
fn a_present_copy_is_fetched_as_its_plaintext() {
    let r = rig();
    assert_eq!(
        r.at(&mut FetchState::default(), Duration::ZERO),
        Fetched::Plain(r.plain.clone())
    );
}

#[test]
fn an_absent_copy_is_lost_only_after_three_tries_spanning_ten_minutes() {
    let r = rig();
    r.sink.remove(&r.key);
    let mut s = FetchState::default();
    for now in [Duration::ZERO, MIN, 2 * MIN] {
        assert!(
            matches!(r.at(&mut s, now), Fetched::Retry { .. }),
            "{now:?}"
        );
    }
    assert_eq!(
        r.at(&mut s, 9 * MIN),
        Fetched::Retry {
            after: MIN,
            reason: "the bucket reports the object absent".into()
        }
    );
    assert_eq!(r.at(&mut s, 10 * MIN), Fetched::Lost);
}

#[test]
fn an_absent_copy_beside_an_absent_store_descriptor_is_unreachable_and_never_lost() {
    let r = rig();
    r.sink.remove(&r.key);
    r.sink.remove(&Keys::new(STORE).store());
    let mut s = FetchState::default();
    for n in 0..50u32 {
        assert!(matches!(
            r.at(&mut s, n * 10 * MIN),
            Fetched::Unreachable { .. }
        ));
    }
}

#[test]
fn a_bucket_that_does_not_answer_is_unreachable_and_never_lost() {
    let r = rig();
    r.sink.kill_at(Some(0));
    let mut s = FetchState::default();
    for n in 0..50u32 {
        assert!(matches!(
            r.at(&mut s, n * 10 * MIN),
            Fetched::Unreachable { .. }
        ));
    }
    r.sink.kill_at(None);
    assert_eq!(r.at(&mut s, 600 * MIN), Fetched::Plain(r.plain.clone()));
}

#[test]
fn the_third_bad_download_of_a_copy_is_a_loss() {
    let r = rig();
    r.sink.fault(&r.key, Some(SinkFault::Corrupt));
    let mut s = FetchState::default();
    assert!(matches!(
        r.at(&mut s, Duration::ZERO),
        Fetched::Retry { .. }
    ));
    assert!(matches!(r.at(&mut s, MIN), Fetched::Retry { .. }));
    assert_eq!(r.at(&mut s, 2 * MIN), Fetched::Lost);
}

#[test]
fn a_copy_the_bucket_reports_with_another_hash_is_lost_at_once() {
    let r = rig();
    r.sink.set(&r.key, b"another object");
    assert_eq!(
        r.at(&mut FetchState::default(), Duration::ZERO),
        Fetched::Lost
    );
}

#[test]
fn a_copy_whose_plaintext_is_not_the_files_is_a_bad_download() {
    let mut r = rig();
    r.file.description.hash = [0; 32];
    let mut s = FetchState::default();
    assert_eq!(
        r.at(&mut s, Duration::ZERO),
        Fetched::Retry {
            after: Duration::from_secs(1),
            reason: "the plaintext hash is not the file's".into()
        }
    );
}

#[test]
fn a_copy_the_key_does_not_open_is_unreachable_not_lost() {
    let r = rig();
    let other = SinkSource::new(r.sink.clone(), TestEnvelope::new([2; 32]), STORE, judge());
    let mut s = FetchState::default();
    for n in 0..5u32 {
        let got = block_on(other.fetch(&r.file, &mut s, n * MIN));
        assert!(matches!(got, Fetched::Unreachable { .. }), "{got:?}");
    }
}
