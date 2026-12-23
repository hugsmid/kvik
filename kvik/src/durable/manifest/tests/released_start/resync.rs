//! Position holders below the kept log after a release get a resync (chunk track design §6.2 C3e1, X-7).

use super::*;
use crate::consume::{DeliveryKind, Funnel, ResyncCause, Select, Start};
use crate::store::Store;

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

pub(super) fn seal_more(r: &Rig, w: &Arc<Writer>, id: SeriesId, n: usize) {
    let base = w.log().as_ref().unwrap().stats().sealed_segments;
    for k in 0..n {
        emit(w, id, 100 + 10 * k as i64, &format!("SEG-{k}"));
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(w, id, 101 + 10 * k as i64, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > base + k as u64
        });
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Below {
    /// The lower two compacted, still kept.
    Kept,
    /// The lower two compacted and released.
    Released,
    /// Nothing compacted and the lowest segment gone.
    Lost,
    /// The lower two compacted and recorded released, the second unlinked, the output recorded lost with its
    /// sources abandoned: the lowest segment, the cursor's, still local. The upper recorded segment is the one
    /// unlinked, an order the executor never produces; the entries-before-resync rule does not depend on it.
    Abandoned,
}

/// The deliveries to a consumer whose cursor is in the lowest segment, and the store's delivery stats after them.
fn behind_after(name: &str, below: Below) -> (Vec<DeliveryKind>, crate::health::DeliveryStats) {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let w = s.writer().unwrap().clone();
    let id = define(&w);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    while c.try_next().unwrap().is_some() {}
    block_on(c.route(Funnel::facts(Select::Ids(vec![id])))).unwrap();
    emit(&w, id, 1, "SEEN");
    while let Some(d) = c.try_next().unwrap() {
        block_on(c.confirm(d.id)).unwrap();
    }
    let cursor = s.consumer_stats("c").unwrap().cursor;
    drop(c);
    seal_more(&r, &w, id, 3);
    let gone = match below {
        Below::Lost => vec![describe(&r, w.store_id, &sealed_names(&r)[0])],
        Below::Abandoned => {
            let gone = compact_and_release(&r, &w, 2, true);
            unlink(&r, &gone[1..]);
            let f = super::lost_file::live_compacted(&w).remove(0);
            super::lost_file::damage(&r, &f);
            let done = w
                .record_file_lost(crate::lost::RecordLost {
                    abandon_sources: true,
                    ..super::lost_file::call(&f)
                })
                .unwrap();
            assert_eq!(done.abandoned.segments, vec![gone[0].file_id], "{done:?}");
            vec![]
        }
        _ => compact_and_release(&r, &w, 2, true),
    };
    emit(&w, id, 1_000, "ABOVE");
    block_on(s.shutdown()).unwrap();
    drop((w, s));
    if below != Below::Kept {
        unlink(&r, &gone);
    }
    let s = block_on(Store::open(r.config.clone())).unwrap();
    assert_eq!(s.consumer_stats("c").unwrap().cursor, cursor);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let mut kinds = Vec::new();
    while let Some(d) = c.try_next().unwrap() {
        kinds.push(d.kind.clone());
        block_on(c.confirm(d.id)).unwrap();
    }
    let stats = s.stats().delivery;
    block_on(s.shutdown()).unwrap();
    (kinds, stats)
}

#[test]
fn a_consumer_whose_cursor_is_in_a_released_segment_gets_a_cursor_behind_log_resync_and_no_replay()
{
    let (kinds, stats) = behind_after("resync-behind", Below::Released);
    assert_eq!(
        stats.refresh_errors, 0,
        "a released position is no read error"
    );
    match kinds.first() {
        Some(DeliveryKind::Resync(rp)) => assert_eq!(rp.cause, ResyncCause::CursorBehindLog),
        other => panic!("first delivery {other:?}, every one {kinds:?}"),
    }
    assert!(
        !kinds.iter().any(|k| matches!(k, DeliveryKind::Fact(_))),
        "no fact replayed from a later position: {kinds:?}"
    );
}

#[test]
fn a_consumer_behind_in_compacted_segments_still_kept_replays_them_without_a_cursor_behind_log() {
    let (kinds, _) = behind_after("resync-kept", Below::Kept);
    assert!(
        !kinds.iter().any(
            |k| matches!(k, DeliveryKind::Resync(rp) if rp.cause == ResyncCause::CursorBehindLog)
        ),
        "{kinds:?}"
    );
    assert!(
        kinds
            .iter()
            .filter(|k| matches!(k, DeliveryKind::Fact(_)))
            .count()
            >= 6,
        "every fact above the cursor replayed: {kinds:?}"
    );
}

#[test]
fn a_consumer_behind_a_lost_segment_nothing_compacted_covers_gets_no_cursor_behind_log() {
    let (kinds, _) = behind_after("resync-lost", Below::Lost);
    assert!(
        !kinds.iter().any(
            |k| matches!(k, DeliveryKind::Resync(rp) if rp.cause == ResyncCause::CursorBehindLog)
        ),
        "{kinds:?}"
    );
    assert!(
        kinds.iter().any(|k| matches!(k, DeliveryKind::Fact(_))),
        "read past as damage: {kinds:?}"
    );
}

/// Spec §4 Resync (N3): a consumer whose cursor is in an abandoned segment still local is served that segment's
/// entries before the resync over the released one above it.
#[test]
fn a_consumer_behind_an_abandoned_local_segment_gets_its_entries_before_the_resync() {
    let (kinds, stats) = behind_after("resync-abandoned", Below::Abandoned);
    assert_eq!(stats.refresh_errors, 0);
    let resync = kinds
        .iter()
        .position(|k| matches!(k, DeliveryKind::Resync(_)))
        .unwrap_or_else(|| panic!("no resync: {kinds:?}"));
    assert!(
        kinds[..resync]
            .iter()
            .any(|k| matches!(k, DeliveryKind::Fact(_))),
        "the local segment's entries come first: {kinds:?}"
    );
}

/// Q-7025: a start after a file-scoped loss recorded below every consumer's cursor sends that consumer nothing
/// beyond the resume every start sends.
#[test]
fn a_start_after_a_file_loss_recorded_below_every_cursor_sends_the_consumer_nothing() {
    use crate::lost::{CompactedFile, RecordLost};
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig("lost-below-cursor", true);
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let w = s.writer().unwrap().clone();
    let id = define(&w);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    while c.try_next().unwrap().is_some() {}
    block_on(c.route(Funnel::facts(Select::Ids(vec![id])))).unwrap();
    seal_more(&r, &w, id, 3);
    let gone = compact_and_release(&r, &w, 2, true);
    unlink(&r, &gone);
    emit(&w, id, 1_000, "ABOVE");
    while let Some(d) = c.try_next().unwrap() {
        block_on(c.confirm(d.id)).unwrap();
    }
    drop(c);
    let f = {
        let sl = slot(&w);
        let d = sl.wait().unwrap();
        d.appender()
            .catalogue()
            .live()
            .find(|e| e.description.kind == kind::COMPACTED)
            .unwrap()
            .description
            .clone()
    };
    r.fs.poke(
        &final_path(&r.dir, f.generation, f.file_id),
        64,
        b"XXXXXXXX",
    );
    let report = w
        .record_file_lost(RecordLost {
            file: CompactedFile {
                generation: f.generation,
                file_id: f.file_id,
            },
            accept_unreadable: false,
            abandon_sources: false,
        })
        .unwrap();
    assert!(report.report.recorded);
    block_on(s.shutdown()).unwrap();
    drop((w, s));
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let mut kinds = Vec::new();
    while let Some(d) = c.try_next().unwrap() {
        kinds.push(d.kind.clone());
        block_on(c.confirm(d.id)).unwrap();
    }
    // Every resumed consumer gets one `Resume` part; the loss must add no reset point and no replay.
    assert!(
        kinds
            .iter()
            .all(|k| matches!(k, DeliveryKind::Resync(p) if p.cause == ResyncCause::Resume)),
        "{kinds:?}"
    );
    block_on(s.shutdown()).unwrap();
}

/// Q-12517, X-7: a new generation whose first segment is released gives a catch-up from before the restore a resync
/// at its boundary, and nothing of the generation is replayed from a later position.
#[test]
fn a_catch_up_from_before_a_restore_into_a_released_start_of_the_new_generation_gets_a_resync_and_no_replay()
 {
    use crate::durable::restore::open_tests as restored;
    use kvik_backup::fake::MemSink;
    const DST: &str = "restored";
    let rr = restored::Rig::new();
    let config = |dir: &str| {
        let mut c = rr.config(dir);
        c.log.min_sync_interval = Duration::ZERO;
        c.limits.consumer_queue = 16;
        c.env.delivery_records = Some(64);
        c
    };
    let s = block_on(Store::open(config("source"))).unwrap();
    let id = block_on(s.define_series(restored::gauge("a/b/one"))).unwrap();
    let c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![id])))).unwrap();
    drop(c);
    (0..200).for_each(|k| restored::emit(&s, id, k, 0.0));
    rr.seal(&s, "source");
    restored::shut(s);
    let sink = Arc::new(MemSink::new());
    rr.upload("source", &sink);
    let end = rr.restore(DST, sink).unwrap();
    let r = Rig {
        fs: rr.fs.clone(),
        clock: rr.clock.clone(),
        dir: DST.into(),
        config: config(DST),
    };
    // `compact_and_release` lists the segments itself.
    listing::LISTS.set(false);
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let w = s.writer().unwrap().clone();
    for part in 0..3 {
        let sealed = w.log().as_ref().unwrap().stats().sealed_segments;
        (0..100).for_each(|k| restored::emit(&s, id, 1_000 * (part + 1) + k, 0.0));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            s.tick().unwrap();
            w.log().as_ref().unwrap().stats().sealed_segments > sealed
        });
    }
    let new = sealed_names(&r)
        .iter()
        .position(|n| n.generation > end.generation)
        .unwrap();
    // The old generation's segments are compacted with it and kept; a record names segments of one generation.
    let gone = compact_and_release(&r, &w, new + 1, false).split_off(new);
    let released = Residence {
        segments: gone.clone(),
        residence: RELEASED_NO_COPY,
    };
    slot(&w)
        .wait()
        .unwrap()
        .append(released.to_body(), 12)
        .unwrap();
    unlink(&r, &gone);

    let mut c = block_on(s.consumer("c", Start::Time(Timestamp(0)), Select::None)).unwrap();
    let mut take = || {
        let (mut facts, mut causes) = (Vec::new(), Vec::new());
        while let Some(d) = c.try_next().unwrap() {
            match &d.kind {
                DeliveryKind::Fact(f) => facts.push(f.position),
                DeliveryKind::Resync(p) => causes.push(p.cause),
                _ => {}
            }
            block_on(c.confirm(d.id)).unwrap();
        }
        (facts, causes)
    };
    let (facts, causes) = take();
    assert_eq!(facts.len(), 200, "the old generation, all of it");
    assert!(facts.iter().all(|p| p.generation == end.generation));
    assert_eq!(causes.last(), Some(&ResyncCause::CursorBehindLog));
    assert_eq!(s.stats().delivery.refresh_errors, 0);
    restored::emit(&s, id, 9_000, 0.0);
    let (facts, causes) = take();
    assert_eq!((facts.len(), causes.len()), (1, 0), "live after the resync");
    assert!(facts[0].generation > end.generation);
    restored::shut(s);
}
