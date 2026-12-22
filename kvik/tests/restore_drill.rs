//! Gate 8.4: a store backs itself up, releases its log, and a restore of its bucket reads the same (spec §8 Restore,
//! Restore drill). Public API, real files, the S3 sink over an in-memory bucket.

mod common;
#[path = "restore_drill/support.rs"]
mod support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use common::durable::{gauge, num};
use kvik::{
    BackupError, Consumer, DefineError, Delivery, DeliveryKind, EmitError, Fault, Funnel, Health,
    Position, QueryError, Reader, ReaderConfig, RestoreMode, ResyncCause, Select, SeriesId, Start,
    Store, View, WriteError,
};
use kvik_files::desc::kind;
use kvik_sink::fake::FakeBucket;

use support::{
    Fed, KEY, RELEASES, Reads, Rig, assert_same, at_rest, attach, block_on, contents, copies,
    healthy, price, read, state, wait,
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

/// Rounds of ingest with a timed seal after each: a gauge, a versioned series with corrections, a gauge defined
/// midway, late data and a revision. Returns the store's and the model's position after the second round.
fn ingest_history(fed: &mut Fed<'_>, a: &Store) -> (Position, Position) {
    let power = fed.define(a, gauge("site/a/power"));
    let tariff = fed.define(a, price("site/b/tariff"));
    let mut level = None;
    let mut cut = None;
    for round in 0..6_i64 {
        if round == 2 {
            level = Some(fed.define(a, gauge("site/c/level")));
        }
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
            // A later version, then an earlier one, of an instant already recorded; late data; a repeat.
            let t = (round - 1) * 20;
            fed.emit(a, &[num(tariff, t, 0.5).changed_at(3)]);
            fed.emit(a, &[num(tariff, t, 0.25).changed_at(2)]);
            fed.emit(a, &[num(power, -600 - round, 99.0)]);
            fed.emit(a, &[num(power, t, (t * 3 % 17) as f64)]);
        }
        fed.rig.wait_sealed("a", a, fed.acked());
        if round == 1 {
            cut = fed.last;
        }
    }
    cut.unwrap()
}

/// Waits for a compacted file in the bucket, then for a release, and returns the segments gone.
fn release(
    r: &Rig,
    a: &Store,
    bucket: &FakeBucket,
    before: &BTreeSet<(u32, u64)>,
) -> BTreeSet<(u32, u64)> {
    let id = r.store_id("a");
    wait(
        "a compacted file in the bucket",
        || state(a),
        || (!copies(bucket, id, kind::COMPACTED).is_empty()).then_some(()),
    );
    let gone = r.wait_released("a", a, before);
    let copied = copies(bucket, id, kind::LOG_SEGMENT);
    assert!(gone.is_subset(&copied), "{gone:?} gone, {copied:?} copied");
    gone
}

/// The next `n` deliveries.
fn take(c: &mut Consumer, n: usize) -> Vec<Delivery> {
    (0..n).map(|_| block_on(c.next()).unwrap()).collect()
}

fn superseded_by_the_first_restore(s: &Store) -> bool {
    matches!(
        s.health(),
        Health::ReadOnly {
            cause: Fault::Superseded { generation: 1 },
            ..
        }
    )
}

fn assert_retired(s: &Store, id: SeriesId) {
    assert!(superseded_by_the_first_restore(s), "{}", state(s));
    let e = block_on(s.emit(&[num(id, 9_000, 1.0)]));
    assert!(
        matches!(
            e,
            Err(EmitError::ReadOnly(Fault::Superseded { generation: 1 }))
        ),
        "{e:?}"
    );
    let e = block_on(s.shutdown());
    assert!(
        matches!(
            e,
            Err(WriteError::ReadOnly(Fault::Superseded { generation: 1 }))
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

    let cut = ingest_history(&mut fed, &a);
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
    assert!(healthy(&a), "{}", state(&a));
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
    assert_eq!(r.restore("b", &sink, KEY, RestoreMode::Drill).unwrap(), end);
    let b = r.open("b");
    assert_drill(&b, power, end);
    assert_same(
        &Reads::of(&b.reader(), &ids, p_tail, cut.0),
        &of_a,
        "the drill and A",
    );
    block_on(b.shutdown()).unwrap();
    assert!(contents(&bucket) == before, "the drill changed the bucket");

    // It supersedes nothing: A goes on.
    for i in 0..5 {
        fed.emit(&a, &[num(power, 5_000 + i, i as f64)]);
    }
    let p = fed.acked();
    at_rest(&a, p);
    assert!(healthy(&a), "{}", state(&a));

    // A full restore while A still runs.
    let of_a = Reads::of(&a.reader(), &ids, p, cut.0);
    let end = a.stats().backup.backed_up_through.unwrap();
    assert!(end >= p);
    assert_eq!(r.restore("c", &sink, KEY, RestoreMode::Full).unwrap(), end);
    let c = r.open("c");
    let st = c.stats().restore;
    assert_eq!(
        (st.generation, st.restored_end, st.drill),
        (1, Some(end), false)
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
            DeliveryKind::GenerationChanged { from: 0, to: 1 }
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
            superseded_by_the_first_restore(&a).then_some(())
        },
    );
    assert_retired(&a, power);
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
    assert!(p_c > end && p_c.generation == 1, "{p_c} after {end}");
    at_rest(&c, p_c);
    assert!(healthy(&c), "{}", state(&c));

    // A's directory opened again: the attach finds the claim.
    let a = r.open("a");
    let e = attach(&a, &sink);
    assert!(
        matches!(e, Err(BackupError::Superseded { generation: 1 })),
        "{e:?}"
    );
    assert_retired(&a, power);

    // A drill from the bucket as the second generation left it.
    let of_c = Reads::of(&c.reader(), &ids, p_c, cut.0);
    let end = c.stats().backup.backed_up_through.unwrap();
    assert_eq!(r.restore("d", &sink, KEY, RestoreMode::Drill).unwrap(), end);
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

fn assert_drill(s: &Store, id: SeriesId, end: Position) {
    let st = s.stats().restore;
    assert!(st.drill && !st.restoring, "{st:?}");
    assert_eq!(st.restored_end, Some(end));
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
    let e = attach(s, &Arc::new(FakeBucket::new().sink()));
    assert!(matches!(e, Err(BackupError::Drill)), "{e:?}");
}

/// Q-12788: a restore's first mark names no segment, and a read as of a time looks in none above it. Any answer but
/// the fact is wrong; the first commit of the restored store mends it, which a drill never makes.
#[test]
fn a_read_as_of_a_time_finds_nothing_in_a_restored_store_before_its_first_commit() {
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
    r.restore("b", &sink, KEY, RestoreMode::Drill).unwrap();
    r.restore("c", &sink, KEY, RestoreMode::Full).unwrap();
    let (b, c) = (r.open("b"), r.open("c"));
    for s in [&b, &c] {
        assert_eq!(read(&s.reader(), id, View::AsOf(p)).unwrap().len(), 1);
    }
    for s in [&b, &c].map(|s| Reader::open(ReaderConfig::new(s.dir()).env(r.env())).unwrap()) {
        assert_eq!(read(&s, id, view).unwrap(), []);
    }
    // The clock moves on, so that the commit is after the time asked for.
    r.clock.advance(Duration::from_secs(1));
    block_on(c.emit(&[num(id, 1, 1.0)])).unwrap();
    assert_eq!(read(&c.reader(), id, view).unwrap().len(), 1);
    for s in [a, b, c] {
        let _ = block_on(s.shutdown());
    }
}

/// Q-12789: the reader that looked in a segment before its release takes it for missing afterwards.
#[test]
fn a_read_as_of_a_time_fails_in_a_reader_that_looked_in_a_segment_since_released() {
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
    let e = read(&a.reader(), id, view);
    assert!(matches!(e, Err(QueryError::NotAvailable { .. })), "{e:?}");
    let other = Reader::open(ReaderConfig::new(a.dir()).env(r.env())).unwrap();
    assert_eq!(read(&other, id, view).unwrap().len(), 4);
    block_on(a.shutdown()).unwrap();
}
