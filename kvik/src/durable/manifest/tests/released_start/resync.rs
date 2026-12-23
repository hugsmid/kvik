//! Position holders below the kept log after a release get a resync (chunk track design §6.2 C3e1, X-7).

use super::*;
use crate::consume::{DeliveryKind, Funnel, ResyncCause, Select, Start};
use crate::store::Store;

pub(super) fn block_on<F: std::future::Future>(f: F) -> F::Output {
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

/// Spec §4 Overflow, Q-12806: a consumer that fell behind live and whose next entry is released before it catches up is
/// given what was queued, then one resync at the head that asks for no forgetting, and is live from there.
#[test]
fn a_catch_up_after_overflow_into_a_released_segment_ends_with_a_cursor_behind_log_resync() {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let mut r = rig("resync-overflow", true);
    r.config.limits.consumer_queue = 2;
    // Few enough that catch-up has to read the log.
    r.config.env.delivery_records = Some(4);
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let w = s.writer().unwrap().clone();
    let id = define(&w);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![id])))).unwrap();
    seal_more(&r, &w, id, 3);
    let gone = compact_and_release(&r, &w, 2, true);
    unlink(&r, &gone);
    emit(&w, id, 1_000, "ABOVE");
    let mut drain = || {
        let mut got = Vec::new();
        while let Some(d) = c.try_next().unwrap() {
            block_on(c.confirm(d.id)).unwrap();
            got.push(d);
        }
        got
    };
    let got = drain();
    let [first, second, resync] = &got[..] else {
        panic!("two queued facts and a resync: {got:?}")
    };
    for (d, text) in [(first, "SEG-0"), (second, "NEXT-0")] {
        assert!(
            matches!(&d.kind, DeliveryKind::Fact(f) if f.value == Value::Text(text.into())),
            "{d:?}"
        );
    }
    let DeliveryKind::Resync(part) = &resync.kind else {
        panic!("{resync:?}")
    };
    assert_eq!(
        (part.cause, part.forget_above, part.last),
        (ResyncCause::CursorBehindLog, None, true)
    );
    emit(&w, id, 1_001, "LIVE");
    let after = drain();
    assert_eq!(after.len(), 1, "{after:?}");
    assert!(!after[0].flags.replayed);
    assert_eq!(
        after[0].position.sequence,
        resync.position.sequence + 1,
        "the resync is at the head"
    );
    assert_eq!(s.stats().delivery.refresh_errors, 0);
    block_on(s.shutdown()).unwrap();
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
