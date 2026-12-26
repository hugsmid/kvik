//! Gate 8.4: a store backs itself up, releases its log, and a restore of its bucket reads the same (spec §8 Restore,
//! Restore drill). Public API, real files, the S3 sink over an in-memory bucket.

mod common;
#[path = "restore_drill/support.rs"]
mod support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::durable::{gauge, num};
use kvik::{
    BackupError, BackupRefusal, BackupStats, Consumer, ConsumerError, DefineError, Delivery,
    DeliveryKind, EmitError, Encryption, Fault, Funnel, Health, Position, Reader, ReaderConfig,
    Reason, RestoreMode, ResyncCause, Select, SeriesId, SinkError, Start, Store, View, WriteError,
};
use kvik_backup::keys::{Keys, ObjectName};
use kvik_files::desc::kind;
use kvik_sink::S3Sink;
use kvik_sink::fake::{Checksums, FakeBucket, FakeOp, Fault as Injected};

use support::{
    Fed, KEY, RELEASES, RETRY_PATIENCE, Reads, Rig, assert_same, at_rest, attach, block_on,
    contents, copies, healthy, price, read, state, unchanged, uploaded, wait, wait_for,
    wait_healthy,
};

#[test]
fn e24_a_timed_seal_covers_every_position_acknowledged_before_it() {
    let r = Rig::new("e24");
    let s = r.open("a");
    let id = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    let mut t = 0;
    for calls in [1, 7, 40] {
        let mut last = None;
        for _ in 0..calls {
            t += 1;
            last = block_on(s.emit(&[num(id, t, t as f64)])).unwrap().last();
        }
        // The manual clock stands still: only real time seals.
        r.wait_sealed("a", &s, last.unwrap());
    }
    block_on(s.shutdown()).unwrap();
}

/// Q-12786: the environment's clock moves no seal, so a test on it seals by a short real interval.
#[test]
fn the_environment_clock_seals_nothing() {
    let r = Rig::new("env-clock");
    let s = block_on(Store::open(r.config("a", Duration::from_secs(3_600)))).unwrap();
    let id = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    r.clock.advance(Duration::from_secs(2 * 3_600));
    s.tick().unwrap();
    block_on(s.emit(&[num(id, 1, 1.0)])).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(r.sealed("a").is_empty(), "{}", state(&s));
    block_on(s.shutdown()).unwrap();
}

/// What `at_rest` waits for: its two still seconds would hide a condition gone missing.
#[test]
fn a_store_with_a_file_or_a_position_to_upload_is_not_at_rest() {
    let p = |sequence| Position {
        generation: 0,
        sequence,
    };
    let mut rest = BackupStats::default();
    rest.backed_up_through = Some(p(5));
    rest.queued_records = 1;
    assert!(uploaded(&rest, p(5)));
    assert!(!uploaded(&rest, p(6)));
    let mut queued = rest.clone();
    queued.queued_files = 1;
    assert!(!uploaded(&queued, p(5)));
    rest.queued_records = 2;
    assert!(!uploaded(&rest, p(5)));
}

/// A round of ingest and the timed seal after it: a gauge, a versioned series with corrections, a gauge defined
/// midway, late data and a repeat.
fn ingest_round(fed: &mut Fed<'_>, a: &Store, round: i64) {
    match round {
        0 => {
            fed.define(a, gauge("site/a/power"));
            fed.define(a, price("site/b/tariff"));
        }
        2 => {
            fed.define(a, gauge("site/c/level"));
        }
        _ => {}
    }
    let (power, tariff, level) = (fed.ids[0], fed.ids[1], fed.ids.get(2).copied());
    for i in 0..20 {
        let t = round * 20 + i;
        let mut call = vec![num(power, t, (t * 3 % 17) as f64)];
        if i % 5 == 0 {
            call.push(num(tariff, t, t as f64).changed_at(1));
        }
        if let Some(level) = level {
            call.push(num(level, t, -(t as f64)));
        }
        fed.emit(a, &call);
    }
    if round > 0 {
        // A later version, then an earlier one, of an instant already recorded.
        let t = (round - 1) * 20;
        fed.emit(a, &[num(tariff, t, 0.5).changed_at(3)]);
        fed.emit(a, &[num(tariff, t, 0.25).changed_at(2)]);
        fed.emit(a, &[num(power, -600 - round, 99.0)]);
        fed.emit(a, &[num(power, t, (t * 3 % 17) as f64)]);
    }
    fed.rig.wait_sealed("a", a, fed.acked());
}

/// Waits for a compacted file in the bucket, then for a release, and returns the segments gone.
fn release(
    r: &Rig,
    a: &Store,
    bucket: &FakeBucket,
    before: &BTreeSet<(u32, u64)>,
) -> BTreeSet<(u32, u64)> {
    let id = r.store_id("a");
    wait_for(
        RETRY_PATIENCE,
        "a compacted file in the bucket",
        || state(a),
        || (!copies(bucket, id, kind::COMPACTED).is_empty()).then_some(()),
    );
    // Q-12792: the loss watch moves only when health is asked, and must not stand in a segment to be released.
    assert!(healthy(a), "{}", state(a));
    let gone = r.wait_released("a", a, before);
    let copied = copies(bucket, id, kind::LOG_SEGMENT);
    assert!(gone.is_subset(&copied), "{gone:?} gone, {copied:?} copied");
    gone
}

/// The next `n` deliveries.
fn take(c: &mut Consumer, n: usize) -> Vec<Delivery> {
    (0..n).map(|_| block_on(c.next()).unwrap()).collect()
}

/// Whether a claim up to `by` retired the store: a restore called again has claimed more than one generation.
fn superseded(s: &Store, by: u32) -> bool {
    matches!(
        s.health(),
        Health::ReadOnly {
            cause: Fault::Superseded { generation },
            ..
        } if (1..=by).contains(&generation)
    )
}

fn assert_retired(s: &Store, id: SeriesId, by: u32) {
    assert!(superseded(s, by), "{}", state(s));
    assert!(!healthy(s));
    let e = block_on(s.emit(&[num(id, 9_000, 1.0)]));
    assert!(
        matches!(
            e,
            Err(EmitError::ReadOnly(Fault::Superseded { generation })) if (1..=by).contains(&generation)
        ),
        "{e:?}"
    );
    let e = block_on(s.shutdown());
    assert!(
        matches!(
            e,
            Err(WriteError::ReadOnly(Fault::Superseded { generation })) if (1..=by).contains(&generation)
        ),
        "{e:?}"
    );
}

#[test]
fn a_store_made_backup_restores_end_to_end() {
    let r = Rig::new("end-to-end");
    let bucket = FakeBucket::new();
    let sink = Arc::new(bucket.sink());
    let model = r.model();
    let a = r.open("a");
    attach(&a, &sink).unwrap();
    let mut fed = Fed {
        rig: &r,
        model: &model,
        ids: Vec::new(),
        last: None,
    };

    ingest_round(&mut fed, &a, 0);
    ingest_round(&mut fed, &a, 1);
    let cut = fed.last.unwrap();
    for round in 2..6 {
        ingest_round(&mut fed, &a, round);
    }
    let ids = fed.ids.clone();
    let [power, ..] = ids[..] else { unreachable!() };
    let mut c = block_on(a.consumer("watch", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![power])))).unwrap();
    fed.emit(&a, &[num(power, 200, 1.0)]);
    let d = take(&mut c, 1).remove(0);
    assert!(matches!(&d.kind, DeliveryKind::Fact(f) if f.position == fed.acked()));
    block_on(c.confirm(d.id)).unwrap();
    drop(c);
    r.wait_sealed("a", &a, fed.acked());
    at_rest(&a, fed.acked());
    let sealed = r.sealed("a");
    assert!(sealed.len() >= 4, "{sealed:?}");
    let gone = release(&r, &a, &bucket, &sealed);

    // The tail. What was acknowledged last, not the driver's figure, is what the restore must reach.
    for i in 0..10 {
        fed.emit(&a, &[num(power, 4_000 + i, i as f64)]);
    }
    let (p_tail, m_tail) = fed.last.unwrap();
    at_rest(&a, p_tail);
    wait_healthy(&a);
    let of_a = Reads::of(&a.reader(), &ids, p_tail, cut.0);
    let of_model = Reads::of(&model.reader(), &ids, m_tail, cut.1);
    assert_same(
        &of_a.clone().without_positions(),
        &of_model.without_positions(),
        "A and the model",
    );
    // The lowest segments go first, so the first facts now come from compacted files alone.
    assert_eq!(gone.is_empty(), !RELEASES);

    // A drill of the running store.
    let end = a.stats().backup.backed_up_through.unwrap();
    let before = contents(&bucket);
    assert_eq!(r.restored("b", &sink, RestoreMode::Drill).0, end);
    let b = r.open("b");
    assert_drill(&b, power, end);
    assert_same(
        &Reads::of(&b.reader(), &ids, p_tail, cut.0),
        &of_a,
        "the drill and A",
    );
    block_on(b.shutdown()).unwrap();
    assert!(unchanged(&bucket, &before), "the drill changed the bucket");

    // It supersedes nothing: A goes on.
    for i in 0..5 {
        fed.emit(&a, &[num(power, 5_000 + i, i as f64)]);
    }
    let p = fed.acked();
    at_rest(&a, p);
    wait_healthy(&a);

    // A full restore while A still runs.
    let of_a = Reads::of(&a.reader(), &ids, p, cut.0);
    let end = a.stats().backup.backed_up_through.unwrap();
    assert!(end >= p);
    let (got, refused) = r.restored("c", &sink, RestoreMode::Full);
    assert_eq!(got, end);
    let claimed = refused + 1;
    let c = r.open("c");
    let report = c.stats().restore.report.unwrap();
    assert_eq!(
        (report.generation, report.restored_end, report.drill),
        (claimed, end, false)
    );
    assert_same(
        &Reads::of(&c.reader(), &ids, p, cut.0),
        &of_a,
        "the restore and A",
    );
    let mut watch = block_on(c.consumer("watch", Start::Now, Select::None)).unwrap();
    let got = take(&mut watch, 2);
    assert!(
        matches!(
            got[0].kind,
            DeliveryKind::GenerationChanged { from: 0, to } if to == claimed
        ),
        "{got:?}"
    );
    assert!(
        matches!(&got[1].kind, DeliveryKind::Resync(p) if p.cause == ResyncCause::GenerationChanged),
        "{got:?}"
    );
    drop(watch);

    // A reads the claims before its next record goes up, so it must have one to send.
    let mut t = 6_000;
    wait(
        "A superseded",
        || state(&a),
        || {
            t += 1;
            let e = block_on(a.emit(&[num(power, t, 1.0)]));
            assert!(
                matches!(
                    e,
                    Ok(_) | Err(EmitError::ReadOnly(_) | EmitError::OutcomeUnknown(_))
                ),
                "{e:?}"
            );
            superseded(&a, claimed).then_some(())
        },
    );
    assert_retired(&a, power, claimed);
    drop(a);

    attach(&c, &sink).unwrap();
    let mut last = None;
    for i in 0..10 {
        last = block_on(c.emit(&[num(power, 7_000 + i, i as f64)]))
            .unwrap()
            .last();
        r.clock.advance(Duration::from_secs(1));
    }
    let p_c = last.unwrap();
    assert!(p_c > end && p_c.generation == claimed, "{p_c} after {end}");
    at_rest(&c, p_c);
    wait_healthy(&c);

    // A's directory opened again: the attach finds the claim.
    let a = r.open("a");
    let e = attach(&a, &sink);
    assert!(
        matches!(e, Err(BackupError::Superseded { generation }) if (1..=claimed).contains(&generation)),
        "{e:?}"
    );
    assert_retired(&a, power, claimed);

    // A drill from the bucket as the second generation left it.
    let of_c = Reads::of(&c.reader(), &ids, p_c, cut.0);
    let end = c.stats().backup.backed_up_through.unwrap();
    assert_eq!(r.restored("d", &sink, RestoreMode::Drill).0, end);
    let d = r.open("d");
    assert_drill(&d, power, end);
    assert_same(
        &Reads::of(&d.reader(), &ids, p_c, cut.0),
        &of_c,
        "the second drill and C",
    );
    for s in [d, c, model] {
        block_on(s.shutdown()).unwrap();
    }
}

/// Shuts `a` down while the bucket holds a round's put under `prefix`, then lets the put land unseen by the store and
/// starts the store again on its directory.
fn killed_in_upload(
    fed: &mut Fed<'_>,
    a: Store,
    round: i64,
    bucket: &FakeBucket,
    prefix: &str,
    sink: &Arc<S3Sink>,
) -> Store {
    bucket.hold_puts(prefix);
    ingest_round(fed, &a, round);
    wait(
        "a held put",
        || state(&a),
        || (bucket.waiting() > 0).then_some(()),
    );
    block_on(a.shutdown()).unwrap();
    assert!(bucket.waiting() > 0);
    drop(a);
    let (keys, puts) = (bucket.keys(), bucket.count(FakeOp::Put));
    bucket.release();
    let landed = wait(
        "the held put in the bucket",
        || format!("{keys:?}"),
        || bucket.keys().into_iter().find(|k| !keys.contains(k)),
    );
    assert!(landed.starts_with(prefix), "{landed}");
    assert!(bucket.count(FakeOp::Put) > puts);
    let a = fed.rig.open("a");
    attach(&a, sink).unwrap();
    a
}

#[test]
fn a_store_made_backup_restores_end_to_end_through_faults() {
    let r = Rig::new("faults");
    let bucket = FakeBucket::new();
    // Held for the whole test: the last sink to go joins its workers, one of which a held request blocks.
    let sink = Arc::new(bucket.sink());
    let model = r.model();
    let mut a = r.open("a");
    attach(&a, &sink).unwrap();
    let mut fed = Fed {
        rig: &r,
        model: &model,
        ids: Vec::new(),
        last: None,
    };
    bucket.set_list_lag(3);

    // Faults the sink's own six attempts pass over.
    for (op, fault) in [
        (FakeOp::Put, Injected::TimeoutAfter),
        (FakeOp::Put, Injected::CutUpload),
        (FakeOp::Head, Injected::Status(503)),
        (FakeOp::Put, Injected::TimeoutBefore),
    ] {
        bucket.inject(op, fault);
    }
    ingest_round(&mut fed, &a, 0);
    at_rest(&a, fed.acked());
    assert_eq!(bucket.pending_faults(), 0);
    assert_eq!(a.stats().backup.retries, 0);

    // More than its six: the store's upload thread waits and tries again.
    for _ in 0..8 {
        bucket.inject(FakeOp::Put, Injected::Status(503));
    }
    ingest_round(&mut fed, &a, 1);
    let cut = fed.last.unwrap();
    at_rest(&a, fed.acked());
    assert_eq!(bucket.pending_faults(), 0);
    assert!(a.stats().backup.retries > 0);

    // A record that landed unknown to the store, then a segment that landed with no record.
    let keys = Keys::new(r.store_id("a"));
    a = killed_in_upload(&mut fed, a, 2, &bucket, &keys.records_prefix(0), &sink);
    for (op, fault) in [
        (FakeOp::List, Injected::TimeoutBefore),
        (FakeOp::Get, Injected::TruncatedBody),
        (FakeOp::Put, Injected::TimeoutAfter),
    ] {
        bucket.inject(op, fault);
    }
    a = killed_in_upload(&mut fed, a, 3, &bucket, &keys.log_prefix(0), &sink);
    ingest_round(&mut fed, &a, 4);
    at_rest(&a, fed.acked());
    assert_eq!(bucket.pending_faults(), 0);
    let ids = fed.ids.clone();
    let power = ids[0];
    let sealed = r.sealed("a");
    let gone = release(&r, &a, &bucket, &sealed);
    assert_eq!(gone.is_empty(), !RELEASES);

    // The tail's objects stay out of the next listings.
    bucket.set_list_lag(20);
    bucket.inject(FakeOp::Put, Injected::TimeoutAfter);
    for i in 0..10 {
        fed.emit(&a, &[num(power, 4_000 + i, i as f64)]);
    }
    let (p_tail, m_tail) = fed.last.unwrap();
    at_rest(&a, p_tail);
    wait_healthy(&a);
    let of_a = Reads::of(&a.reader(), &ids, p_tail, cut.0);
    let of_model = Reads::of(&model.reader(), &ids, m_tail, cut.1);
    assert_same(
        &of_a.clone().without_positions(),
        &of_model.without_positions(),
        "A and the model",
    );

    // A drill whose listing lags fails, to be called again, and never ends lower (spec §8 Generations; Q-12790).
    let end = a.stats().backup.backed_up_through.unwrap();
    let before = contents(&bucket);
    let (got, refused) = r.restored("b", &sink, RestoreMode::Drill);
    assert_eq!(got, end);
    assert!(refused > 0);
    let b = r.open("b");
    assert_drill(&b, power, end);
    assert_same(
        &Reads::of(&b.reader(), &ids, p_tail, cut.0),
        &of_a,
        "the drill and A",
    );
    assert!(unchanged(&bucket, &before), "the drill changed the bucket");
    wait_healthy(&a);
    for s in [b, a, model] {
        block_on(s.shutdown()).unwrap();
    }
}

fn assert_drill(s: &Store, id: SeriesId, end: Position) {
    let report = s.stats().restore.report.unwrap();
    assert!(report.drill, "{report:?}");
    assert_eq!(report.restored_end, end);
    let e = block_on(s.emit(&[num(id, 9_000, 1.0)]));
    assert!(matches!(e, Err(EmitError::ReadOnly(Fault::Drill))), "{e:?}");
    let e = block_on(s.define_series(gauge("site/z/power")));
    assert!(
        matches!(
            e,
            Err(DefineError::Write(WriteError::ReadOnly(Fault::Drill)))
        ),
        "{e:?}"
    );
    let e = block_on(s.consumer("watch", Start::Now, Select::None)).err();
    assert!(
        matches!(
            e,
            Some(ConsumerError::Write(WriteError::ReadOnly(Fault::Drill)))
        ),
        "{e:?}"
    );
    let e = attach(s, &Arc::new(FakeBucket::new().sink()));
    assert!(matches!(e, Err(BackupError::Drill)), "{e:?}");
}

/// Attaches with `key` to a bucket that must be refused for `why`, and checks that health says so and nothing is
/// attached.
fn assert_refused(s: &Store, sink: &Arc<S3Sink>, key: [u8; 32], why: BackupRefusal) {
    let e = block_on(s.attach_backup(sink.clone(), Encryption::Key(key)));
    assert!(
        matches!(e, Err(BackupError::Refused(r)) if r == why),
        "{why:?}: {e:?}"
    );
    assert_eq!(refusals(s), [why]);
    assert!(!s.stats().backup.attached);
}

fn refusals(s: &Store) -> Vec<BackupRefusal> {
    let Health::Degraded { reasons } = s.health() else {
        return Vec::new();
    };
    reasons
        .iter()
        .filter_map(|r| match r {
            Reason::BackupRefused(r) => Some(*r),
            _ => None,
        })
        .collect()
}

#[test]
fn a_refused_bucket_and_a_wrong_key_are_reported() {
    let r = Rig::new("refused");
    let bucket = FakeBucket::new();
    let sink = Arc::new(bucket.sink());
    let a = r.open("a");
    let id = block_on(a.define_series(gauge("site/a/power"))).unwrap();
    let p = block_on(a.emit(&[num(id, 0, 1.0)]))
        .unwrap()
        .last()
        .unwrap();
    let only_probes = || {
        let keys = Keys::new(r.store_id("a"));
        bucket.keys().iter().all(|k| {
            matches!(
                keys.parse(k),
                Some(ObjectName::Probe | ObjectName::ChecksumProbe(_))
            )
        })
    };

    bucket.set_checksums(Checksums::NotReported);
    // Q-12791: the sink fails the probe before it can refuse the bucket, so health names no refusal.
    let e = attach(&a, &sink);
    assert!(
        matches!(&e, Err(BackupError::Sink(SinkError::Failed { reason })) if reason.contains("SHA-256")),
        "{e:?}"
    );
    assert!(refusals(&a).is_empty() && !a.stats().backup.attached);
    bucket.set_checksums(Checksums::Checked);
    bucket.set_ignores_conditions(true);
    assert_refused(&a, &sink, KEY, BackupRefusal::NoConditionalWrites);
    bucket.set_ignores_conditions(false);
    assert!(only_probes(), "{:?}", bucket.keys());
    attach(&a, &sink).unwrap();
    assert!(refusals(&a).is_empty(), "{}", state(&a));
    at_rest(&a, p);
    block_on(a.shutdown()).unwrap();
    drop(a);
    let before = contents(&bucket);

    // The bucket now holds A sealed with `KEY`.
    let other_key = [8; 32];
    let a = r.open("a");
    assert_refused(&a, &sink, other_key, BackupRefusal::WrongKey);
    let b = r.open("b");
    assert_refused(&b, &sink, KEY, BackupRefusal::OtherStore);
    for mode in [RestoreMode::Drill, RestoreMode::Full] {
        let e = r.restore("c", &sink, other_key, mode);
        assert!(matches!(e, Err(BackupError::WrongKey)), "{e:?}");
    }
    assert!(contents(&bucket) == before, "a refusal changed the bucket");

    attach(&a, &sink).unwrap();
    attach(&b, &Arc::new(FakeBucket::new().sink())).unwrap();
    for s in [a, b] {
        assert!(refusals(&s).is_empty(), "{}", state(&s));
        block_on(s.shutdown()).unwrap();
    }
}

/// Q-12788: a restore's first mark names no segment. The writer of a full restore's store moves it soon after it opens;
/// a drill has no writer.
#[test]
fn a_read_as_of_a_time_finds_the_fact_in_a_restored_store_before_its_first_commit() {
    let r = Rig::new("as-of-time-restored");
    let sink = Arc::new(FakeBucket::new().sink());
    let a = r.open("a");
    attach(&a, &sink).unwrap();
    let id = block_on(a.define_series(gauge("site/a/power"))).unwrap();
    let p = block_on(a.emit(&[num(id, 0, 1.0)]))
        .unwrap()
        .last()
        .unwrap();
    let view = View::AsOfTime(r.clock.wall());
    at_rest(&a, p);
    assert_eq!(read(&a.reader(), id, view).unwrap().len(), 1);
    r.restored("b", &sink, RestoreMode::Drill);
    r.restored("c", &sink, RestoreMode::Full);
    let (b, c) = (r.open("b"), r.open("c"));
    for s in [&b, &c] {
        assert_eq!(read(&s.reader(), id, View::AsOf(p)).unwrap().len(), 1);
    }
    let fresh = |s: &Store| {
        let reader = Reader::open(ReaderConfig::new(s.dir()).env(r.env())).unwrap();
        read(&reader, id, view).unwrap()
    };
    for s in [&b, &c] {
        assert_eq!(fresh(s).len(), 1);
    }
    for s in [a, b, c] {
        let _ = block_on(s.shutdown());
    }
}

/// The drill's store holds what the source had acknowledged through the restored end, and nothing after it.
#[test]
fn a_drill_beside_a_source_that_goes_on_writing_reads_as_the_source_did_at_the_restored_end() {
    let r = Rig::new("drill-beside-writes");
    let sink = Arc::new(FakeBucket::new().sink());
    let a = r.open("a");
    attach(&a, &sink).unwrap();
    let id = block_on(a.define_series(gauge("site/a/power"))).unwrap();
    let emit = |i: i64| {
        let ack = block_on(a.emit(&[num(id, i, i as f64)])).unwrap();
        ack.last().unwrap()
    };
    let first = emit(0);
    at_rest(&a, first);
    let done = AtomicBool::new(false);
    let (ends, last) = std::thread::scope(|s| {
        let writes = s.spawn(|| {
            let mut i = 0;
            let mut last = first;
            while !done.load(Ordering::Relaxed) || i < 20 {
                i += 1;
                last = emit(i);
            }
            last
        });
        let ends = ["b", "c", "d"].map(|name| {
            let began = a.stats().backup.backed_up_through.unwrap();
            let (end, _) = r.restored(name, &sink, RestoreMode::Drill);
            assert!(end >= began, "{end} {began}");
            wait(
                "more backed up",
                || state(&a),
                || (a.stats().backup.backed_up_through > Some(end)).then_some(()),
            );
            end
        });
        done.store(true, Ordering::Relaxed);
        (ends, writes.join().unwrap())
    });
    assert!(ends.is_sorted() && ends[2] < last, "{ends:?} {last}");
    for (name, end) in ["b", "c", "d"].into_iter().zip(ends) {
        let b = r.open(name);
        assert_drill(&b, id, end);
        let theirs = read(&a.reader(), id, View::AsOf(end)).unwrap();
        assert_eq!(read(&b.reader(), id, View::History).unwrap(), theirs);
        block_on(b.shutdown()).unwrap();
    }
    block_on(a.shutdown()).unwrap();
}

/// Q-12789.
#[test]
fn a_read_as_of_a_time_goes_on_in_a_reader_that_looked_in_a_segment_since_released() {
    if !RELEASES {
        return;
    }
    let r = Rig::new("as-of-time-released");
    let a = r.open("a");
    let id = block_on(a.define_series(gauge("site/a/power"))).unwrap();
    for i in 0..4 {
        let p = block_on(a.emit(&[num(id, i, 1.0)]))
            .unwrap()
            .last()
            .unwrap();
        let got = read(&a.reader(), id, View::AsOf(p)).unwrap();
        assert_eq!(got.len(), i as usize + 1);
        r.wait_sealed("a", &a, p);
    }
    let view = View::AsOfTime(r.clock.wall());
    assert_eq!(read(&a.reader(), id, view).unwrap().len(), 4);
    let sealed = r.sealed("a");
    r.wait_released("a", &a, &sealed);
    assert_eq!(read(&a.reader(), id, view).unwrap().len(), 4);
    let other = Reader::open(ReaderConfig::new(a.dir()).env(r.env())).unwrap();
    assert_eq!(read(&other, id, view).unwrap().len(), 4);
    block_on(a.shutdown()).unwrap();
}

/// Q-12792: health last asked while the loss watch stood in a segment since released.
#[test]
fn health_asked_before_a_release_and_again_after_it_says_losses_unknown_until_a_restart() {
    if !RELEASES {
        return;
    }
    let r = Rig::new("watch-released");
    let a = r.open("a");
    let id = block_on(a.define_series(gauge("site/a/power"))).unwrap();
    let mut watched = BTreeSet::new();
    for i in 0..4 {
        let p = block_on(a.emit(&[num(id, i, 1.0)]))
            .unwrap()
            .last()
            .unwrap();
        r.wait_sealed("a", &a, p);
        // The first segment: the registry file may not reach a later one for 15 minutes of real time (Q-10480).
        if i == 0 {
            assert!(healthy(&a), "{}", state(&a));
            watched.extend(r.sealed("a").last().copied());
        }
    }
    assert_eq!(watched.len(), 1);
    r.wait_released("a", &a, &watched);
    for _ in 0..2 {
        let Health::Degraded { reasons } = a.health() else {
            panic!("{}", state(&a));
        };
        assert!(
            reasons
                .iter()
                .any(|r| matches!(r, Reason::LossesUnknown { .. })),
            "{reasons:?}"
        );
    }
    assert!(a.losses().is_empty());
    assert_eq!(read(&a.reader(), id, View::History).unwrap().len(), 4);
    block_on(a.shutdown()).unwrap();
    drop(a);
    let a = r.open("a");
    assert!(healthy(&a), "{}", state(&a));
    block_on(a.shutdown()).unwrap();
}

/// Q-12790: one call tries a lagging listing once, so the caller calls again, and a full restore claims a generation
/// at each call.
#[test]
fn a_full_restore_over_a_lagging_listing_claims_a_generation_at_every_call() {
    let r = Rig::new("lagging-full");
    let bucket = FakeBucket::new();
    let sink = Arc::new(bucket.sink());
    let a = r.open("a");
    attach(&a, &sink).unwrap();
    bucket.set_list_lag(20);
    let id = block_on(a.define_series(gauge("site/a/power"))).unwrap();
    let p = block_on(a.emit(&[num(id, 0, 1.0)]))
        .unwrap()
        .last()
        .unwrap();
    at_rest(&a, p);
    let (_, refused) = r.restored("c", &sink, RestoreMode::Full);
    assert!(refused > 0);
    let c = r.open("c");
    let report = c.stats().restore.report.unwrap();
    assert_eq!(report.generation, refused + 1);
    assert_eq!(read(&c.reader(), id, View::History).unwrap().len(), 1);
    block_on(c.shutdown()).unwrap();
    block_on(a.shutdown()).unwrap();
}
