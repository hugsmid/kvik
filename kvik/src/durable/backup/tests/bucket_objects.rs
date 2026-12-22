//! Objects in the bucket that the store did not write or can no longer read (Q-13037, Q-13039).

use std::ops::Range;

use super::superseded::sealed_claim;
use super::*;
use crate::{RestoreMode, RestoreOptions};

/// The largest object [`Count`] reads.
const LARGEST: u64 = 1 << 16;

/// A bucket that counts its `get`s, answers no more than `limit` of them and reads no object above [`LARGEST`].
struct Count {
    inner: MemSink,
    gets: AtomicU64,
    limit: u64,
}

impl BackupSink for Count {
    fn put<'a>(&'a self, k: &'a str, b: Arc<[u8]>, s: [u8; 32]) -> SinkFuture<'a, Stored> {
        self.inner.put(k, b, s)
    }
    fn stat<'a>(&'a self, k: &'a str) -> SinkFuture<'a, Option<Stored>> {
        self.inner.stat(k)
    }
    fn get<'a>(&'a self, k: &'a str, r: Option<Range<u64>>) -> SinkFuture<'a, Vec<u8>> {
        if self.gets.fetch_add(1, Ordering::SeqCst) >= self.limit {
            let reason = "too many reads".into();
            return Box::pin(async { Err(SinkError::Failed { reason }) });
        }
        let size = self.inner.objects().get(k).map_or(0, |o| o.len() as u64);
        if size > LARGEST && r.is_none() {
            let limit = LARGEST;
            return Box::pin(async move { Err(SinkError::TooLarge { size, limit }) });
        }
        self.inner.get(k, r)
    }
    fn list<'a>(&'a self, p: &'a str, after: Option<&'a str>) -> SinkFuture<'a, ListPage> {
        self.inner.list(p, after)
    }
}

/// A bucket holding a closed store of two series, `n` facts each, and that store's keys.
fn filled(r: &Rig, n: i64) -> (Arc<Count>, Keys) {
    let sink = Arc::new(Count {
        inner: MemSink::new(),
        gets: AtomicU64::new(0),
        limit: 1_000,
    });
    let s = open(r);
    attach(&s, sink.clone()).unwrap();
    ingest(r, &s, n, 5);
    wait_idle(&s);
    let keys = Keys::new(w(&s).store_id);
    shut(s);
    (sink, keys)
}

fn restore(
    r: &Rig,
    sink: &Arc<Count>,
    dir: &str,
    options: impl Into<RestoreOptions>,
) -> Result<Position, BackupError> {
    block_on(Store::restore_in(dir, sink.clone(), KEY, options, r.env())).map(|r| r.restored_end)
}

/// An object no `get` of [`Count`] reads.
fn oversized() -> Vec<u8> {
    vec![0; 2 * LARGEST as usize]
}

#[test]
fn a_drill_and_a_full_restore_read_one_object_more_for_a_marker_key_at_the_end_of_the_range() {
    let r = Rig::new();
    let (sink, keys) = filled(&r, 10);
    let mut runs = Vec::new();
    for dir in ["before", "drill", "full"] {
        let mode = match dir {
            "full" => RestoreMode::Full,
            _ => RestoreMode::Drill,
        };
        sink.gets.store(0, Ordering::SeqCst);
        let end = restore(&r, &sink, dir, mode).unwrap();
        runs.push((end, sink.gets.load(Ordering::SeqCst)));
        sink.inner.set(&keys.marker(0, u64::MAX), b"x");
    }
    let (end, gets) = runs[0];
    assert_eq!(runs[1..], [(end, gets + 1), (end, gets + 1)]);
}

#[test]
fn a_restarted_store_uploads_everything_beside_a_marker_key_at_the_end_of_the_range() {
    for object in [b"x".to_vec(), oversized()] {
        restarted_beside_a_last_marker(&object);
    }
}

fn restarted_beside_a_last_marker(object: &[u8]) {
    let r = Rig::new();
    let (sink, keys) = filled(&r, 10);
    sink.inner.set(&keys.marker(0, u64::MAX), object);
    let end = restore(&r, &sink, "drill", RestoreMode::Drill);
    assert!(end.is_ok(), "{end:?}");
    sink.gets.store(0, Ordering::SeqCst);
    let s = open(&r);
    attach(&s, sink.clone()).unwrap();
    let id = block_on(s.define_series(gauge("site/c/power"))).unwrap();
    emit(&s, id, 100, 1.0);
    r.seal(&s, SRC);
    wait_idle(&s);
    assert_eq!(backup_reason(&s), None);
    // The store descriptor and the two markers read; a put is checked with `stat`.
    let gets = sink.gets.load(Ordering::SeqCst);
    assert!(gets <= 4, "{gets}");
    shut(s);
}

#[test]
fn an_object_that_does_not_open_is_named_by_restore_and_by_the_stall() {
    named_by_restore_and_by_the_stall(b"x");
}

#[test]
fn an_object_above_the_sinks_limit_is_named_by_restore_and_by_the_stall() {
    named_by_restore_and_by_the_stall(&oversized());
}

/// Beside `object` under a record's key.
fn named_by_restore_and_by_the_stall(object: &[u8]) {
    let r = Rig::new();
    let (sink, keys) = filled(&r, 10);
    let key = keys.record(0, 0xf_ffff);
    sink.inner.set(&key, object);
    let e = restore(&r, &sink, "drill", RestoreMode::Drill).unwrap_err();
    let BackupError::RestoreFailed { reason, .. } = &e else {
        panic!("{e:?}");
    };
    assert!(reason.starts_with(&format!("{key}: ")), "{reason}");
    let s = open(&r);
    attach(&s, sink.clone()).unwrap();
    until("never stalled", || backup_reason(&s).is_some());
    let Some(Reason::BackupStalled { error, .. }) = backup_reason(&s) else {
        panic!("{:?}", backup_reason(&s));
    };
    assert!(error.starts_with(&format!("{key}: ")), "{error}");
    shut(s);
}

#[test]
fn a_store_descriptor_above_the_sinks_limit_is_named_by_restore() {
    let r = Rig::new();
    let (sink, keys) = filled(&r, 10);
    let mut object = sink.inner.objects()[&keys.store()].clone();
    object.resize(oversized().len(), 0);
    sink.inner.set(&keys.store(), &object);
    let e = restore(&r, &sink, "drill", RestoreMode::Drill).unwrap_err();
    let BackupError::RestoreFailed { reason, .. } = &e else {
        panic!("{e:?}");
    };
    assert!(reason.starts_with(&keys.store()), "{reason}");
}

/// Q-13036: told at once with its key, and a claim above it still supersedes the store.
#[test]
fn an_object_above_the_sinks_limit_under_a_claims_key_is_no_claim() {
    let r = Rig::new();
    let (sink, keys) = filled(&r, 10);
    let s = open(&r);
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    sink.inner.set(&keys.claim(1), &oversized());
    let id = block_on(s.define_series(gauge("site/c/power"))).unwrap();
    emit(&s, id, 2_000, 1.0);
    r.seal(&s, SRC);
    until("never stalled", || backup_reason(&s).is_some());
    let Some(Reason::BackupStalled { error, .. }) = backup_reason(&s) else {
        panic!("{:?}", backup_reason(&s));
    };
    assert!(error.contains(&keys.claim(1)), "{error}");
    sink.inner.set(&keys.claim(2), &sealed_claim(&s, 2));
    until("never superseded", || w(&s).backup.superseded() == Some(2));
}

/// Objects of another store beside those of `sink`; its id.
fn with_another_store(sink: &Count) -> [u8; 16] {
    let id = [0; 16];
    sink.inner.set(&Keys::new(id).store(), b"x");
    id
}

#[test]
fn a_bucket_of_two_stores_restores_the_one_asked_for() {
    let r = Rig::new();
    let (sink, keys) = filled(&r, 10);
    let alone = restore(&r, &sink, "alone", RestoreMode::Drill).unwrap();
    let other = with_another_store(&sink);
    let e = restore(&r, &sink, "none", RestoreMode::Drill).unwrap_err();
    let ids = vec![other, keys.store_id()];
    assert!(
        matches!(&e, BackupError::SeveralStores { store_ids } if *store_ids == ids),
        "{e:?}"
    );
    for (dir, mode) in [("drill", RestoreMode::Drill), ("full", RestoreMode::Full)] {
        let one = RestoreOptions::new(mode).store_id(keys.store_id());
        assert_eq!(restore(&r, &sink, dir, one).unwrap(), alone);
        let t = r.open(dir).unwrap();
        assert!(t.series("site/a/power").is_ok());
        shut(t);
    }
}

#[test]
fn an_unknown_store_id_is_no_store() {
    let r = Rig::new();
    let (sink, _) = filled(&r, 10);
    let one = RestoreOptions::new(RestoreMode::Full).store_id([9; 16]);
    let before = sink.inner.objects();
    let e = restore(&r, &sink, "none", one).unwrap_err();
    assert!(matches!(e, BackupError::NoStore), "{e:?}");
    assert_eq!(sink.inner.objects(), before);
}

#[test]
fn a_resume_under_another_store_id_is_refused() {
    let r = Rig::new();
    let (sink, keys) = filled(&r, 10);
    let end = restore(&r, &sink, "again", RestoreMode::Drill).unwrap();
    let other = with_another_store(&sink);
    let of = |id| RestoreOptions::new(RestoreMode::Drill).store_id(id);
    let e = restore(&r, &sink, "again", of(other)).unwrap_err();
    assert!(e.to_string().contains("another store id"), "{e}");
    assert_eq!(
        restore(&r, &sink, "again", of(keys.store_id())).unwrap(),
        end
    );
    assert_eq!(
        restore(&r, &sink, "again", RestoreMode::Drill).unwrap(),
        end
    );
}
