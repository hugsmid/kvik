//! The check beside the upload steps: when it runs, waits and clears its error, and when the copy answers are told.

use kvik_log::fs::FaultOp;

use super::*;
use crate::{Reading, Value};

/// A checker of its own over a store whose thread has stopped, a pass due.
fn alone(r: &Rig, s: &Store, sink: Arc<dyn BackupSink>, fail_retry: Duration) -> Checker {
    let w = w(s);
    w.backup.stop();
    r.clock.advance(30 * DAY);
    let m = w.manifest.as_ref().unwrap();
    let port = port::StorePort::new(m.slot.clone().unwrap(), w, m.rebuilds.clone());
    let tuning = Tuning {
        fail_retry,
        ..fast()
    };
    let envelope = ChunkedXChaCha::new([7; 32], w.store_id);
    Checker::new(w, port, sink, envelope, &tuning)
}

/// A bucket whose listings fail for good.
#[derive(Default)]
struct NoList(MemSink, AtomicU64);

impl BackupSink for NoList {
    fn put<'a>(&'a self, key: &'a str, bytes: Arc<[u8]>, sha: [u8; 32]) -> SinkFuture<'a, Stored> {
        self.0.put(key, bytes, sha)
    }
    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>> {
        self.0.stat(key)
    }
    fn get<'a>(&'a self, key: &'a str, r: Option<Range<u64>>) -> SinkFuture<'a, Vec<u8>> {
        self.0.get(key, r)
    }
    fn list<'a>(&'a self, prefix: &'a str, _: Option<&'a str>) -> SinkFuture<'a, ListPage> {
        self.1.fetch_add(1, Ordering::SeqCst);
        let key = prefix.into();
        Box::pin(async move { Err(SinkError::NotFound { key }) })
    }
}

#[test]
fn a_step_that_failed_holds_the_next_off() {
    let hour = Duration::from_secs(3_600);
    let r = Rig::new();
    let s = open(&r);
    attached(&r, &s);
    let sink = Arc::new(NoList::default());
    let mut c = alone(&r, &s, sink.clone(), hour);
    let stop = AtomicBool::new(false);
    let clock = &*w(&s).env.clock;
    assert_eq!(c.step(clock, true, &stop), Some(Some(hour)));
    assert!(c.stats().error.is_some());
    let left = c.step(clock, true, &stop).unwrap().unwrap();
    assert!(left > Duration::ZERO && left < hour, "{left:?}");
    assert_eq!(sink.1.load(Ordering::SeqCst), 1);
    shut(s);
}

/// The last write of a pass fails, so the step after it has nothing left to do but that write.
#[test]
fn an_idle_step_clears_the_error() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    let mut c = alone(&r, &s, sink, Duration::ZERO);
    let stop = AtomicBool::new(false);
    let clock = &*w(&s).env.clock;
    while c.stats().sampled == 0 {
        c.step(clock, true, &stop).unwrap();
        assert_eq!(c.stats().error, None);
    }
    let kind = std::io::ErrorKind::Other;
    r.fs.fail_nth(FaultOp::Create, "BUCKET-CHECK", 0, kind);
    c.step(clock, true, &stop).unwrap();
    assert!(c.stats().error.is_some());
    assert_eq!(c.step(clock, true, &stop), Some(None), "idle");
    assert_eq!(c.stats().error, None);
    shut(s);
}

#[test]
fn a_file_too_large_to_go_up_does_not_stop_the_check() {
    let r = Rig::new();
    let s = open(&r);
    let max = 8 << 10;
    lock(&w(&s).backup.tuning).max_object = max;
    let sink = attached(&r, &s);
    let d = first_segment(&s);
    let a = block_on(s.define_series(gauge("site/c/power"))).unwrap();
    let batch: Vec<Reading> = (0..2_000i64)
        .map(|i| {
            let x = (i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let t = Timestamp(1_767_225_600_000_000_000 + (1_000 + i) * 1_000_000_000);
            Reading::new(a, t, Value::F64((x >> 11) as f64))
        })
        .collect();
    block_on(s.emit(&batch)).unwrap();
    r.seal(&s, SRC);
    until("never stalled", || backup_reason(&s).is_some());
    let why = format!("{:?}", backup_reason(&s));
    assert!(why.contains("above the largest object"), "{why}");
    sink.mem.remove(&keys(&s).file(&d, 0));
    r.clock.advance(30 * DAY);
    until("the lost object was never judged", || {
        r.clock.advance(MIN);
        findings(&r).contains(&(d.file_ref(), Found::LostInBucket))
    });
    shut(s);
}

#[test]
fn an_attach_tells_the_recorded_findings_before_the_first_step_ends() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    let d = first_segment(&s);
    let records = keys(&s).records_prefix(0);
    shut(s);
    let s = open(&r);
    append(&s, finding(&d, Found::LostInBucket));
    // The first step lists the records.
    sink.hold(Op::List, &records);
    attach(&s, sink.clone()).unwrap();
    sink.wait_held();
    assert_eq!(answer(&s, d.file_ref()), CopyAnswer::NoCopy);
    sink.free();
    shut(s);
}

/// The step after the upload waits on its record, so no step of the check comes between.
#[test]
fn an_upload_step_tells_its_copy_record_before_the_next_ends() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    let d = first_segment(&s);
    let key = keys(&s).file(&d, 0);
    sink.mem.remove(&key);
    sink.hold(Op::Put, &key);
    r.clock.advance(30 * DAY);
    until("never judged", || {
        r.clock.advance(MIN);
        findings(&r) == [(d.file_ref(), Found::LostInBucket)]
    });
    sink.wait_held();
    assert_eq!(answer(&s, d.file_ref()), CopyAnswer::NoCopy);
    sink.hold(Op::Put, &keys(&s).records_prefix(0));
    lock(&sink.held).retain(|(_, k)| *k != key);
    lock(&sink.wakers).drain(..).for_each(Waker::wake);
    until("the copy's record never came to its turn", || {
        sink.waiting.load(Ordering::SeqCst) == 2
    });
    assert_eq!(copies(&r, d.file_ref()), 2);
    assert_eq!(answer(&s, d.file_ref()), CopyAnswer::MayCome);
    sink.free();
    shut(s);
}
