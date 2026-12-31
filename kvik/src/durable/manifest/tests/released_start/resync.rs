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
    let mut take = || {
        while let Some(d) = c.try_next().unwrap() {
            kinds.push(d.kind.clone());
            block_on(c.confirm(d.id)).unwrap();
        }
        kinds.iter().any(|k| matches!(k, DeliveryKind::Fact(_)))
    };
    if !take() && below == Below::Lost {
        // It waits until the loss is recorded (spec §4 Resync).
        until("a fact past the loss", || {
            r.clock.advance(Duration::from_millis(500));
            take()
        });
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
    assert_eq!(resyncs_behind_log(&kinds), 1, "{kinds:?}");
    assert!(
        !kinds.iter().any(|k| matches!(k, DeliveryKind::Fact(_))),
        "no fact replayed from a later position: {kinds:?}"
    );
}

fn resyncs_behind_log(kinds: &[DeliveryKind]) -> usize {
    let of = |k: &&DeliveryKind| matches!(k, DeliveryKind::Resync(r) if r.cause == ResyncCause::CursorBehindLog);
    kinds.iter().filter(of).count()
}

/// Everything ready for `c`, confirmed one by one when `confirm`.
fn taken(c: &mut crate::Consumer, confirm: bool) -> Vec<DeliveryKind> {
    let mut kinds = Vec::new();
    while let Some(d) = c.try_next().unwrap() {
        kinds.push(d.kind.clone());
        if confirm {
            block_on(c.confirm(d.id)).unwrap();
        }
    }
    kinds
}

#[test]
fn a_cursor_behind_log_resync_comes_once_a_take_until_it_is_confirmed_and_never_after() {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig("resync-retaken", true);
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let w = s.writer().unwrap().clone();
    let id = define(&w);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![id])))).unwrap();
    emit(&w, id, 1, "SEEN");
    taken(&mut c, true);
    drop(c);
    seal_more(&r, &w, id, 3);
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, id, 1_000, "ABOVE");
    block_on(s.shutdown()).unwrap();
    drop((w, s));
    unlink(&r, &gone);
    let mut config = r.config.clone();
    config.limits.consumer_queue = 2;
    let s = block_on(Store::open(config.clone())).unwrap();
    let w = s.writer().unwrap().clone();
    let take = |s: &Store| block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let mut got = Vec::new();
    for confirm in [false, false, true] {
        got.push(resyncs_behind_log(&taken(&mut take(&s), confirm)));
    }
    let mut c = take(&s);
    for k in 0..5 {
        emit(&w, id, 1_001 + k, "LIVE");
    }
    got.push(resyncs_behind_log(&taken(&mut c, true)));
    drop(c);
    block_on(s.shutdown()).unwrap();
    drop((w, s));
    let s = block_on(Store::open(config)).unwrap();
    got.push(resyncs_behind_log(&taken(&mut take(&s), true)));
    assert_eq!(got, [1, 1, 1, 0, 0]);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_consumer_behind_in_compacted_segments_still_kept_replays_them_without_a_cursor_resyncs_behind_log()
 {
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
fn a_consumer_behind_a_lost_segment_nothing_compacted_covers_gets_no_cursor_resyncs_behind_log() {
    let (kinds, _) = behind_after("resync-lost", Below::Lost);
    assert!(
        !kinds.iter().any(
            |k| matches!(k, DeliveryKind::Resync(rp) if rp.cause == ResyncCause::CursorBehindLog)
        ),
        "{kinds:?}"
    );
    assert!(
        kinds.iter().any(|k| matches!(k, DeliveryKind::Fact(_))),
        "read past as a recorded loss: {kinds:?}"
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

const RESTORED: &str = "restored";

/// A store restored from 200 facts of one series and still open, with 100 new facts for each of `parts` sealed
/// segments, whose deliverer reads the log in chunks for a consumer behind.
struct Restored {
    r: Rig,
    s: Store,
    w: Arc<Writer>,
    id: SeriesId,
    end: crate::types::Position,
    /// Sealed segments of the generation restored.
    old: usize,
}

/// `late`: the last entry before the restore is a definition, not a fact.
fn restored_with(late: bool, parts: i64) -> Restored {
    use crate::durable::restore::open_tests as restored;
    // The source's seals wait for their listing.
    listing::LISTS.set(true);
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
    if late {
        block_on(s.define_series(restored::gauge("a/b/late"))).unwrap();
    }
    rr.seal(&s, "source");
    restored::shut(s);
    let sink = Arc::new(kvik_backup::fake::MemSink::new());
    rr.upload("source", &sink);
    let end = rr.restore(RESTORED, sink).unwrap();
    let r = Rig {
        fs: rr.fs.clone(),
        clock: rr.clock.clone(),
        dir: RESTORED.into(),
        config: config(RESTORED),
    };
    // `compact_and_release` lists the segments itself.
    listing::LISTS.set(false);
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let w = s.writer().unwrap().clone();
    for part in 0..parts {
        (0..100).for_each(|k| restored::emit(&s, id, 1_000 * (part + 1) + k, 0.0));
        seal_open(&r, &s, &w);
    }
    let old = sealed_names(&r)
        .iter()
        .filter(|n| n.generation == end.generation)
        .count();
    Restored {
        r,
        s,
        w,
        id,
        end,
        old,
    }
}

/// Seals the open segment by its age.
fn seal_open(r: &Rig, s: &Store, w: &Arc<Writer>) {
    let durable = w.log().as_ref().unwrap().stats().durable;
    let all = Some((durable.generation, durable.sequence));
    until("a segment sealed", || {
        r.clock.advance(Duration::from_millis(100));
        s.tick().unwrap();
        // The log may have sealed a part of them by itself, so a count of segments does not tell.
        let last = sealed_names(r).pop();
        last.is_some_and(|n| describe(r, w.store_id, &n).range.map(|x| x.1) == all)
    });
}

/// Takes and confirms up to `most` facts and what comes between them: the facts' positions and the resyncs' causes.
fn take(c: &mut crate::Consumer, most: usize) -> (Vec<crate::types::Position>, Vec<ResyncCause>) {
    let (mut facts, mut causes) = (Vec::new(), Vec::new());
    while facts.len() < most
        && let Some(d) = c.try_next().unwrap()
    {
        match &d.kind {
            DeliveryKind::Fact(f) => facts.push(f.position),
            DeliveryKind::Resync(p) => causes.push(p.cause),
            _ => {}
        }
        block_on(c.confirm(d.id)).unwrap();
    }
    (facts, causes)
}

fn from_the_start(s: &Store) -> crate::Consumer {
    block_on(s.consumer("c", Start::Time(Timestamp(0)), Select::None)).unwrap()
}

fn behind_log(causes: &[ResyncCause]) -> usize {
    let is = |c: &&ResyncCause| **c == ResyncCause::CursorBehindLog;
    causes.iter().filter(is).count()
}

/// Q-12517, X-7: a new generation whose first segment is released gives a catch-up from before the restore a resync
/// at its boundary, and nothing of the generation is replayed from a later position.
#[test]
fn a_catch_up_from_before_a_restore_into_a_released_start_of_the_new_generation_gets_a_resync_and_no_replay()
 {
    use crate::durable::restore::open_tests as restored;
    let Restored {
        r,
        s,
        w,
        id,
        end,
        old,
    } = restored_with(false, 3);
    // The old generation's segments are compacted with it and kept; a record names segments of one generation.
    let gone = compact_and_release(&r, &w, old + 1, false).split_off(old);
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

    let mut c = from_the_start(&s);
    let (facts, causes) = take(&mut c, usize::MAX);
    assert_eq!(facts.len(), 200, "the old generation, all of it");
    assert!(facts.iter().all(|p| p.generation == end.generation));
    assert_eq!(causes.last(), Some(&ResyncCause::CursorBehindLog));
    assert_eq!(s.stats().delivery.refresh_errors, 0);
    restored::emit(&s, id, 9_000, 0.0);
    let (facts, causes) = take(&mut c, usize::MAX);
    assert_eq!((facts.len(), causes.len()), (1, 0), "live after the resync");
    assert!(facts[0].generation > end.generation);
    drop(c);
    restored::shut(s);
}

/// Q-4402, Q-13336: with none of its generation left the consumer is told once, at the first read of the log.
#[test]
fn a_catch_up_from_a_wholly_released_old_generation_is_told_it_is_behind_the_log() {
    use crate::durable::restore::open_tests as restored;
    for late in [false, true] {
        let Restored {
            r,
            s,
            w,
            id,
            end,
            old,
        } = restored_with(late, 3);
        let gone = compact_and_release(&r, &w, old, true);
        unlink(&r, &gone);
        assert!(
            sealed_names(&r)
                .iter()
                .all(|n| n.generation > end.generation)
        );
        let slow = s.stats().delivery.slow_path;
        let mut c = from_the_start(&s);
        let (facts, causes) = take(&mut c, usize::MAX);
        assert_eq!(facts, [], "late {late}");
        assert_eq!(behind_log(&causes), 1, "late {late}: {causes:?}");
        assert_eq!(causes.last(), Some(&ResyncCause::CursorBehindLog));
        let stats = s.stats().delivery;
        assert_eq!(stats.refresh_errors, 0);
        let slow = stats.slow_path - slow;
        assert!(slow <= 2, "late {late}: {slow} reads of the log");
        (0..40).for_each(|k| restored::emit(&s, id, 9_000 + k, 0.0));
        let (facts, causes) = take(&mut c, usize::MAX);
        assert_eq!((facts.len(), causes.len()), (40, 0), "late {late}");
        assert!(facts.windows(2).all(|w| w[0] < w[1]));
        drop(c);
        restored::shut(s);
    }
}

#[test]
fn a_consumer_past_the_released_old_generation_gets_every_kept_fact_once_and_no_resync_behind_the_log()
 {
    let Restored {
        r, s, w, end, old, ..
    } = restored_with(false, 3);
    let mut c = from_the_start(&s);
    let (facts, _) = take(&mut c, 200);
    assert_eq!(facts.last(), Some(&end), "the cursor at the old end");
    drop(c);
    let gone = compact_and_release(&r, &w, old, true);
    unlink(&r, &gone);
    let mut c = from_the_start(&s);
    let (facts, causes) = take(&mut c, usize::MAX);
    assert_eq!(facts.len(), 300);
    assert!(facts.windows(2).all(|w| w[0] < w[1]));
    assert!(facts[0].generation > end.generation);
    assert_eq!(behind_log(&causes), 0, "{causes:?}");
    assert_eq!(s.stats().delivery.refresh_errors, 0);
    drop(c);
    crate::durable::restore::open_tests::shut(s);
}

#[test]
fn a_catch_up_from_a_kept_old_generation_into_the_new_one_gets_every_fact_once() {
    for compacted in [false, true] {
        let Restored { r, s, w, old, .. } = restored_with(false, 3);
        if compacted {
            compact_and_release(&r, &w, old, false);
        }
        let mut c = from_the_start(&s);
        let (facts, causes) = take(&mut c, usize::MAX);
        assert_eq!(facts.len(), 500, "compacted {compacted}");
        assert!(facts.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(behind_log(&causes), 0, "{causes:?}");
        assert_eq!(s.stats().delivery.refresh_errors, 0);
        drop(c);
        crate::durable::restore::open_tests::shut(s);
    }
}

/// T.12 Released log: a K of the generation before the restore starts the scan at the log's first segment.
#[test]
fn a_tree_scan_from_an_older_generation_ends_where_the_log_above_it_was_released() {
    use crate::durable::tree::stretch::dirty_from_log;
    // Segments released past the old generation's.
    for (more, whole) in [(None, true), (Some(0), true), (Some(1), false)] {
        let Restored {
            r, s, w, end, old, ..
        } = restored_with(false, 3);
        if let Some(more) = more {
            let gone = compact_and_release(&r, &w, old, true);
            unlink(&r, &gone);
            let next: Vec<_> = sealed_names(&r)[..more]
                .iter()
                .map(|n| describe(&r, w.store_id, n))
                .collect();
            if !next.is_empty() {
                let released = Residence {
                    segments: next.clone(),
                    residence: RELEASED_NO_COPY,
                };
                let body = released.to_body();
                slot(&w).wait().unwrap().append(body, 12).unwrap();
                unlink(&r, &next);
            }
        }
        let k = kvik_log::writer::Position {
            generation: end.generation,
            sequence: end.sequence,
        };
        let synced = w.log().as_ref().unwrap().sync_mark().unwrap();
        let scan = |k| dirty_from_log(&r.dir, &r.config.env, k, synced);
        assert_eq!(scan(k).is_ok(), whole, "{more:?}");
        let below = kvik_log::writer::Position {
            sequence: end.sequence - 1,
            ..k
        };
        assert_eq!(scan(below).is_ok(), more.is_none(), "{more:?}");
        crate::durable::restore::open_tests::shut(s);
    }
}

/// Q-4402: nothing of a later generation shows that the position's is gone, only the log's end. Nothing is written
/// after: the deliverer's own reader has read into a segment no release takes, the log's highest.
#[test]
fn a_catch_up_from_a_wholly_released_old_generation_is_told_so_with_nothing_written_since_the_restore()
 {
    let Restored { r, s, w, old, .. } = restored_with(false, 0);
    let gone = compact_and_release(&r, &w, old, true);
    unlink(&r, &gone);
    assert_eq!(sealed_names(&r), []);
    let mut c = from_the_start(&s);
    let (facts, causes) = take(&mut c, usize::MAX);
    assert_eq!(facts, []);
    assert_eq!(behind_log(&causes), 1, "{causes:?}");
    drop(c);
    crate::durable::restore::open_tests::shut(s);
}

/// Q-4402: the release rule keeps the highest sealed segment, so within one generation a kept segment always lies
/// above a released position, the open one empty or not.
#[test]
fn in_one_generation_a_consumer_below_the_highest_sealed_segment_is_told_it_is_behind() {
    use crate::durable::restore::open_tests as restored;
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let mut r = rig("resync-highest", true);
    r.config.limits.consumer_queue = 16;
    r.config.env.delivery_records = Some(64);
    // The log's thread sleeps an interval on the wall clock, whatever the test's clock does.
    r.config.log.seal_interval = Duration::from_secs(1);
    r.config.log.min_sync_interval = Duration::ZERO;
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let w = s.writer().unwrap().clone();
    let id = block_on(s.define_series(restored::gauge("a/b/one"))).unwrap();
    let c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![id])))).unwrap();
    drop(c);
    for part in 0..3 {
        (0..100).for_each(|k| restored::emit(&s, id, 1_000 * part + k, 0.0));
        seal_open(&r, &s, &w);
    }
    let names = sealed_names(&r);
    let last = describe(&r, w.store_id, names.last().unwrap()).range;
    let durable = w.log().as_ref().unwrap().stats().durable;
    assert_eq!(
        last.unwrap().1,
        (durable.generation, durable.sequence),
        "the open segment is empty"
    );
    let gone = compact_and_release(&r, &w, names.len() - 1, true);
    unlink(&r, &gone);
    let mut c = from_the_start(&s);
    let (facts, causes) = take(&mut c, usize::MAX);
    assert_eq!(facts, []);
    assert_eq!(behind_log(&causes), 1, "{causes:?}");
    assert_eq!(s.stats().delivery.refresh_errors, 0);
    restored::emit(&s, id, 9_000, 0.0);
    let (facts, causes) = take(&mut c, usize::MAX);
    assert_eq!((facts.len(), causes.len()), (1, 0));
    drop(c);
    block_on(s.shutdown()).unwrap();
}

/// Spec §4 Resync: a file's loss recorded while the store runs is one plain resync for a consumer past it.
#[test]
fn a_consumer_past_a_file_recorded_lost_while_the_store_runs_gets_one_plain_resync() {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig("lost-plain-resync", true);
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let w = s.writer().unwrap().clone();
    let id = define(&w);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![id])))).unwrap();
    seal_more(&r, &w, id, 3);
    let gone = compact_and_release(&r, &w, 2, true);
    unlink(&r, &gone);
    let mut take = || {
        let mut kinds = Vec::new();
        while let Some(d) = c.try_next().unwrap() {
            kinds.push(d.kind.clone());
            block_on(c.confirm(d.id)).unwrap();
        }
        kinds
    };
    emit(&w, id, 1_000, "ABOVE");
    assert!(matches!(take().last(), Some(DeliveryKind::Fact(_))));
    let f = super::lost_file::live_compacted(&w).remove(0);
    super::lost_file::damage(&r, &f);
    for _ in 0..2 {
        w.record_file_lost(super::lost_file::call(&f)).unwrap();
    }
    emit(&w, id, 1_001, "LATER");
    let kinds = take();
    let [DeliveryKind::Resync(p), DeliveryKind::Fact(_)] = &kinds[..] else {
        panic!("{kinds:?}")
    };
    assert_eq!((p.cause, p.forget_above), (ResyncCause::ResetPoint, None));
    block_on(s.shutdown()).unwrap();
}
