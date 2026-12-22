//! The claim marker of a generation (`format.md` A.17 Claim marker; Q-13036, Q-13174): sealed, read by a writer and a
//! restore, and found by existence when a generation is chosen.

mod support;

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use kvik_backup::claim::{self, Above};
use kvik_backup::envelope::Envelope;
use kvik_backup::fake::{MemSink, TestEnvelope, block_on};
use kvik_backup::keys::{ClaimMarker, Keys};
use kvik_backup::plan::PlanMode;
use kvik_backup::restore::{RestoreDriver, RestoreError};
use kvik_log::fs::MemFs;
use kvik_sink_api::{BackupSink, ListPage, SinkError, SinkFuture, Stored};
use support::*;

fn env() -> TestEnvelope {
    TestEnvelope::new(KEY)
}

fn keys() -> Keys {
    Keys::new(ID)
}

fn above(sink: &MemSink, g: u32) -> Above {
    block_on(claim::above(sink, &env(), &keys(), g)).unwrap()
}

fn set(sink: &MemSink, g: u32, object: &[u8]) {
    sink.set(&keys().claim(g), object);
}

fn stored(n: u64) -> MemSink {
    mem_with(&bucket(&mut source(ID, n, false)))
}

#[test]
fn a_claim_is_sealed_and_names_its_key() {
    let sink = Arc::new(stored(2));
    let fs = MemFs::new();
    let (p, _) = restore(&mut restorer(sink.clone(), &fs, PlanMode::Full, KEY)).unwrap();
    let object = sink.objects()[&keys().claim(1)].clone();
    let marker = ClaimMarker {
        generation: 1,
        nonce: p.record.stamp.nonce,
    };
    assert_eq!(object, claim::seal(&env(), &keys(), &marker).unwrap());
    let plain = env().open(&keys().claim(1), &object).unwrap();
    assert_eq!(plain, marker.encode());
    assert_eq!(claim::open(&env(), &keys(), 1, &object), Some(marker));
}

#[test]
fn a_claim_of_another_key_generation_or_store_does_not_open_as_one() {
    let other = [0x11; 16];
    let sealed = |key: &str, plain: &[u8]| env().seal(key, plain).unwrap();
    let plain = |generation| {
        ClaimMarker {
            generation,
            nonce: 5,
        }
        .encode()
    };
    let at = keys().claim(1);
    let long = [plain(1), vec![0]].concat();
    for (what, object) in [
        ("another key", sealed_claim(ID, OTHER_KEY, 1, 5)),
        ("another store", sealed_claim(other, KEY, 1, 5)),
        ("another generation's object", sealed_claim(ID, KEY, 2, 5)),
        ("another generation's marker", sealed(&at, &plain(2))),
        ("a marker of 13 bytes", sealed(&at, &long)),
        ("a marker of 11 bytes", sealed(&at, &long[..11])),
        ("an unsealed marker", plain(1)),
        ("no bytes", Vec::new()),
    ] {
        assert_eq!(claim::open(&env(), &keys(), 1, &object), None, "{what}");
        let sink = MemSink::new();
        set(&sink, 1, &object);
        let want = Above {
            claimed: None,
            foreign: Some(1),
        };
        assert_eq!(above(&sink, 0), want, "{what}");
    }
    let claim = sealed_claim(ID, KEY, 1, 5);
    assert!(claim::open(&env(), &keys(), 1, &claim).is_some());
}

#[test]
fn a_claim_that_opens_above_one_that_does_not_still_supersedes() {
    let sink = MemSink::new();
    assert_eq!(above(&sink, 0), Above::default());
    set(&sink, 1, b"claim");
    set(&sink, 2, &sealed_claim(ID, KEY, 2, 5));
    set(&sink, 3, b"claim");
    set(&sink, 5, &sealed_claim(ID, KEY, 5, 5));
    let found = |claimed, foreign| Above { claimed, foreign };
    assert_eq!(above(&sink, 0), found(Some(2), Some(1)));
    assert_eq!(above(&sink, 1), found(Some(2), Some(3)));
    assert_eq!(above(&sink, 2), found(None, Some(3)));
    assert_eq!(above(&sink, 3), Above::default());
    set(&sink, 4, &sealed_claim(ID, KEY, 4, 5));
    assert_eq!(above(&sink, 0), found(Some(5), Some(1)));
}

/// A bucket whose claims `stat` reports and `get` does not find.
struct Gone(MemSink);

impl BackupSink for Gone {
    fn put<'a>(&'a self, key: &'a str, bytes: Arc<[u8]>, sha: [u8; 32]) -> SinkFuture<'a, Stored> {
        self.0.put(key, bytes, sha)
    }
    fn get<'a>(&'a self, key: &'a str, _: Option<Range<u64>>) -> SinkFuture<'a, Vec<u8>> {
        Box::pin(std::future::ready(Err(SinkError::NotFound {
            key: key.into(),
        })))
    }
    fn list<'a>(&'a self, prefix: &'a str, after: Option<&'a str>) -> SinkFuture<'a, ListPage> {
        self.0.list(prefix, after)
    }
    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>> {
        self.0.stat(key)
    }
}

#[test]
fn a_claim_that_vanishes_between_stat_and_get_is_retried() {
    let sink = Gone(MemSink::new());
    set(&sink.0, 1, &sealed_claim(ID, KEY, 1, 5));
    let e = block_on(claim::above(&sink, &env(), &keys(), 0)).unwrap_err();
    assert!(e.is_transient(), "{e:?}");
    assert!(e.to_string().contains(&keys().claim(1)), "{e}");
}

/// Q-13036: the size alone tells it, so nothing is downloaded.
#[test]
fn an_object_of_another_size_than_a_claims_is_no_claim_unread_and_hides_none_above_it() {
    let sink = FaultSink::new(MemSink::new());
    let object = sealed_claim(ID, KEY, 1, 5);
    for len in [0, object.len() - 1, object.len() + 1, 1 << 17] {
        let mut b = object.clone();
        b.resize(len, 0);
        set(&sink.inner, 1, &b);
        sink.set(&keys().claim(1), Some(Fault::Oversize));
        for claimed in [None, Some(2)] {
            sink.inner.remove(&keys().claim(2));
            if claimed.is_some() {
                set(&sink.inner, 2, &sealed_claim(ID, KEY, 2, 5));
            }
            let foreign = Some(1);
            let found = block_on(claim::above(&sink, &env(), &keys(), 0));
            assert_eq!(found, Ok(Above { claimed, foreign }), "{len} bytes");
        }
    }
    assert_eq!(sink.count("get", &keys().claim(1)), 0);
}

/// A generation is free only while no object lies under its claim's key, whatever that object is.
#[test]
fn a_restore_skips_any_taken_generation() {
    let sink = Arc::new(stored(2));
    set(&sink, 1, b"claim");
    set(&sink, 2, &sealed_claim(ID, KEY, 2, 5));
    set(&sink, 3, b"claim");
    let before = sink.objects();
    for mode in [PlanMode::Drill, PlanMode::Full] {
        let fs = MemFs::new();
        let (p, _) = restore(&mut restorer(sink.clone(), &fs, mode, KEY)).unwrap();
        assert_eq!((p.record.generation, p.record.source_generation), (4, 0));
    }
    let direct = block_on(claim::claim(&sink, &env(), &keys(), 0, 6)).unwrap();
    assert_eq!(direct, 5);
    let after = sink.objects();
    assert!(before.iter().all(|(k, v)| after[k] == *v));
    assert_eq!(claim_in(&after, ID, KEY, 4).generation, 4);
}

/// Q-13174, at both reads of the claims: after the restore's record, and at a second try past its own claim.
#[test]
fn a_restore_is_not_superseded_by_an_object_that_is_no_claim() {
    let sink = Arc::new(FaultSink::new(stored(2)));
    sink.set(&keys().record(0, 1), Some(Fault::Delay(1)));
    let fs = MemFs::new();
    let mut r = restorer(sink.clone(), &fs, PlanMode::Full, KEY);
    assert!(matches!(block_on(r.prepare(1)), Err(RestoreError::Sink(_))));
    set(&sink.inner, 2, b"claim");
    let p = block_on(r.prepare(1)).unwrap();
    assert_eq!(p.record.generation, 1);
    let again = block_on(restorer(sink.clone(), &fs, PlanMode::Full, KEY).prepare(2)).unwrap();
    assert!(again.resumed);
    set(&sink.inner, 3, &sealed_claim(ID, KEY, 3, 5));
    let r = block_on(restorer(sink, &fs, PlanMode::Full, KEY).prepare(3));
    assert!(
        matches!(r, Err(RestoreError::Superseded { by: 3 })),
        "{r:?}"
    );
}

/// Q-13174, for an object the sink does not read.
#[test]
fn a_restore_and_its_resume_pass_an_object_above_the_sinks_limit_under_the_next_claim() {
    let sink = Arc::new(FaultSink::new(stored(2)));
    set(&sink.inner, 2, &vec![0; 1 << 17]);
    sink.set(&keys().claim(2), Some(Fault::Oversize));
    let fs = MemFs::new();
    for resumed in [false, true] {
        let mut r = restorer(sink.clone(), &fs, PlanMode::Full, KEY);
        let p = block_on(r.prepare(1)).unwrap();
        assert_eq!((p.record.generation, p.resumed), (1, resumed));
    }
}

/// A bucket that rejects the first two puts of a claim, and at the third holds another restore's.
struct Raced {
    inner: MemSink,
    puts: AtomicU32,
}

impl BackupSink for Raced {
    fn put<'a>(&'a self, key: &'a str, bytes: Arc<[u8]>, sha: [u8; 32]) -> SinkFuture<'a, Stored> {
        if key != keys().claim(1) {
            return self.inner.put(key, bytes, sha);
        }
        if self.puts.fetch_add(1, Ordering::SeqCst) == 2 {
            set(&self.inner, 1, &sealed_claim(ID, KEY, 1, 9));
        }
        Box::pin(std::future::ready(Err(SinkError::HashMismatch {
            key: key.into(),
        })))
    }
    fn get<'a>(&'a self, key: &'a str, r: Option<Range<u64>>) -> SinkFuture<'a, Vec<u8>> {
        self.inner.get(key, r)
    }
    fn list<'a>(&'a self, prefix: &'a str, after: Option<&'a str>) -> SinkFuture<'a, ListPage> {
        self.inner.list(prefix, after)
    }
    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>> {
        self.inner.stat(key)
    }
}

#[test]
fn a_last_try_rejected_beside_another_restores_claim_takes_the_next_generation() {
    let sink = Raced {
        inner: MemSink::new(),
        puts: AtomicU32::new(0),
    };
    let taken = block_on(claim::claim(&sink, &env(), &keys(), 0, 5)).unwrap();
    assert_eq!((taken, sink.puts.load(Ordering::SeqCst)), (2, 3));
}

/// The nonce lies in the plaintext and the seal is deterministic: a repeat is the same object, another restore's is
/// not.
#[test]
fn a_put_repeated_after_a_lost_reply_sends_the_same_bytes() {
    let sink = MemSink::new();
    let claim = |nonce| block_on(claim::claim(&sink, &env(), &keys(), 0, nonce)).unwrap();
    assert_eq!(claim(5), 1);
    let first = sink.objects();
    assert_eq!(claim(5), 1);
    assert_eq!(sink.objects(), first);
    assert_eq!(claim(6), 2);
}
