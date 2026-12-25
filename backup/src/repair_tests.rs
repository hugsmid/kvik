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
    let key = keys.file(&description, 0);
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
            restatement: 0,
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
fn a_lookup_downloads_nothing_and_is_judged_as_a_try_is() {
    let r = rig();
    let mut s = FetchState::default();
    let look = |s: &mut FetchState, now| block_on(r.source.look_up(&r.file, s, now));
    // Its download would be a bad one.
    r.sink.fault(&r.key, Some(SinkFault::Corrupt));
    let before = r.sink.ops();
    for n in 0..5 {
        assert_eq!(look(&mut s, n * MIN), Looked::Present);
    }
    assert_eq!(r.sink.ops() - before, 5, "one stat each");
    r.sink.fault(&r.key, None);
    r.sink.remove(&r.key);
    let absent = Looked::Retry {
        after: MIN,
        reason: "the bucket reports the object absent".into(),
    };
    for now in [10 * MIN, 12 * MIN, 19 * MIN] {
        assert!(matches!(look(&mut s, now), Looked::Retry { .. }), "{now:?}");
    }
    assert_eq!(look(&mut s, 19 * MIN), absent);
    assert_eq!(look(&mut s, 20 * MIN), Looked::Lost, "Q-82");
    r.sink.kill_at(Some(0));
    let silent = look(&mut FetchState::default(), 30 * MIN);
    assert!(matches!(silent, Looked::Unreachable { .. }), "{silent:?}");
    r.sink.kill_at(None);
    r.sink.set(&r.key, b"another object");
    let other = look(&mut FetchState::default(), 30 * MIN);
    assert_eq!(other, Looked::Lost, "other content");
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

/// The rig's bucket, with every `stat` of `stat_fails` and every `get` of `get_fails` failing as
/// [`SinkError::Failed`].
struct Refusing {
    inner: std::sync::Arc<MemSink>,
    stat_fails: String,
    get_fails: String,
}

impl kvik_sink_api::BackupSink for Refusing {
    fn put<'a>(
        &'a self,
        key: &'a str,
        b: std::sync::Arc<[u8]>,
        sha: [u8; 32],
    ) -> kvik_sink_api::SinkFuture<'a, kvik_sink_api::Stored> {
        self.inner.put(key, b, sha)
    }
    fn stat<'a>(
        &'a self,
        key: &'a str,
    ) -> kvik_sink_api::SinkFuture<'a, Option<kvik_sink_api::Stored>> {
        if key == self.stat_fails {
            return Box::pin(async { Err(refused()) });
        }
        self.inner.stat(key)
    }
    fn get<'a>(
        &'a self,
        key: &'a str,
        r: Option<std::ops::Range<u64>>,
    ) -> kvik_sink_api::SinkFuture<'a, Vec<u8>> {
        if key == self.get_fails {
            return Box::pin(async { Err(refused()) });
        }
        self.inner.get(key, r)
    }
    fn list<'a>(
        &'a self,
        prefix: &'a str,
        after: Option<&'a str>,
    ) -> kvik_sink_api::SinkFuture<'a, kvik_sink_api::ListPage> {
        self.inner.list(prefix, after)
    }
}

fn refused() -> kvik_sink_api::SinkError {
    kvik_sink_api::SinkError::Failed {
        reason: "credentials refused".into(),
    }
}

#[test]
fn a_fault_that_is_not_about_the_object_is_unreachable_and_never_lost() {
    let store = Keys::new(STORE).store();
    for (what, absent, stat_fails, get_fails) in [
        ("stat", false, true, false),
        ("store descriptor stat", true, false, false),
        ("get", false, false, true),
    ] {
        let r = rig();
        if absent {
            r.sink.remove(&r.key);
        }
        let sink = Refusing {
            inner: r.sink.clone(),
            stat_fails: if absent {
                store.clone()
            } else if stat_fails {
                r.key.clone()
            } else {
                String::new()
            },
            get_fails: if get_fails {
                r.key.clone()
            } else {
                String::new()
            },
        };
        let source = SinkSource::new(sink, TestEnvelope::new([1; 32]), STORE, judge());
        let mut s = FetchState::default();
        for n in 0..50u32 {
            let got = block_on(source.fetch(&r.file, &mut s, n * 10 * MIN));
            assert_eq!(
                got,
                Fetched::Unreachable {
                    reason: "failed: credentials refused".into()
                },
                "{what} at try {n}"
            );
        }
    }
}

#[test]
fn a_wrong_key_or_a_refused_call_backs_off_doubling_and_states_its_reason() {
    let r = rig();
    let wrong = SinkSource::new(r.sink.clone(), TestEnvelope::new([2; 32]), STORE, judge());
    let refusing = SinkSource::new(
        Refusing {
            inner: r.sink.clone(),
            stat_fails: r.key.clone(),
            get_fails: String::new(),
        },
        TestEnvelope::new([1; 32]),
        STORE,
        judge(),
    );
    let sources: [(&dyn DeepSource, &str); 2] = [
        (&wrong, "the backup's key does not open the copy"),
        (&refusing, "failed: credentials refused"),
    ];
    let looked = block_on(refusing.look_up(&r.file, &mut FetchState::default(), MIN));
    let reason = "failed: credentials refused".to_string();
    assert_eq!(looked, Looked::Unreachable { reason });
    for (source, reason) in sources {
        let mut s = FetchState::default();
        let mut now = Duration::ZERO;
        for gap in [1, 2, 4, 8, 16, 32, 64, 120, 120] {
            let got = block_on(source.fetch(&r.file, &mut s, now));
            assert_eq!(
                got,
                Fetched::Unreachable {
                    reason: reason.into()
                },
                "{reason}"
            );
            assert_eq!(s.reason(), reason);
            assert_eq!(s.not_before(), now + Duration::from_secs(gap), "{reason}");
            now = s.not_before();
        }
    }
}

#[test]
fn a_caller_pacing_a_wrong_key_by_not_before_downloads_once_per_back_off() {
    let r = rig();
    let wrong = SinkSource::new(r.sink.clone(), TestEnvelope::new([2; 32]), STORE, judge());
    let mut s = FetchState::default();
    let before = r.sink.ops();
    let mut tries = 0u64;
    for t in 0..600u64 {
        let now = Duration::from_secs(t);
        if now >= s.not_before() {
            block_on(wrong.fetch(&r.file, &mut s, now));
            tries += 1;
        }
    }
    assert_eq!(tries, 11, "1+2+4+…+64 s then every 120 s over ten minutes");
    assert_eq!(
        r.sink.ops() - before,
        2 * tries,
        "one stat and one get a try"
    );
}

#[test]
fn a_copy_that_fails_its_local_read_back_counts_with_bad_downloads_towards_a_loss() {
    let r = rig();
    let mut s = FetchState::default();
    assert_eq!(
        r.at(&mut s, Duration::ZERO),
        Fetched::Plain(r.plain.clone())
    );
    let local = |s: &mut FetchState, now| r.source.bad_download(s, now, "read back".into());
    assert_eq!(
        local(&mut s, Duration::ZERO),
        Fetched::Retry {
            after: judge().retry_first,
            reason: "read back".into()
        }
    );
    r.sink.fault(&r.key, Some(SinkFault::Corrupt));
    assert!(matches!(r.at(&mut s, MIN), Fetched::Retry { .. }));
    assert_eq!(local(&mut s, 2 * MIN), Fetched::Lost);
}
