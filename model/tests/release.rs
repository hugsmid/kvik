//! Release of compacted log segments (§7 Release; X-2 to X-5 of chunk track design 6.3).

mod common;

use common::*;
use kvik_model::engine::{
    Config, ConsumerDecl, ConsumerId, FileClass, FileId, Held, ManifestOp, ManifestRecord, Model,
    RecordLost, ResyncCause, Selection, Start,
};
use kvik_model::recovery::{Acknowledged, LossCause, Outcome};
use kvik_model::registry::SeriesOptions;
use kvik_model::types::Reading;
use kvik_model::types::{HOUR, Kind, Nanos, Position, SECOND, SeriesId, ValueType};

fn model_with(cfg: Config) -> (Model, SeriesId) {
    let consumer = ConsumerDecl {
        id: ConsumerId(1),
        selection: Selection::All,
        capacity: 100,
    };
    let mut m = Model::new(cfg, vec![consumer], T0 + HOUR);
    let s = m
        .define_with(
            "plant/line-1/temperature",
            Kind::Gauge,
            ValueType::Number,
            "degC",
            10 * SECOND,
            SeriesOptions::expected(SECOND),
        )
        .unwrap();
    (m, s)
}

fn num(s: SeriesId, t: Nanos, v: f64) -> Reading {
    Reading::num(s, t, v)
}

const DAY: i64 = 24 * HOUR;

/// Three sealed segments of generation 0, each compacted, the clock synchronised.
fn store() -> Model {
    store_of().0
}

fn store_of() -> (Model, SeriesId) {
    let (mut m, s) = model_with(Config::default());
    m.clock_synchronised = true;
    for k in 0..3 {
        for i in 0..3 {
            m.ingest(vec![num(s, T0 + k * 10 + i, 1.0)]).unwrap();
        }
        m.seal_active();
    }
    m.compact(None).unwrap();
    (m, s)
}

fn segments(m: &Model) -> Vec<FileId> {
    m.disk
        .listed_at(m.disk.latest_epoch())
        .into_iter()
        .filter(|f| m.disk.files[f].class == FileClass::Segment && m.disk.files[f].sealed)
        .collect()
}

#[test]
fn release_removes_all_but_the_highest_sealed_segment_and_keeps_every_fact() {
    let mut m = store();
    let before = durable(&m);
    let segs = segments(&m);
    assert!(segs.len() >= 2);
    m.advance(8 * DAY);
    let released = m.release();
    assert_eq!(released, segs[..segs.len() - 1].to_vec());
    assert_eq!(
        m.released_segments().into_iter().collect::<Vec<_>>(),
        released
    );
    assert_eq!(durable(&m), before);
    m.crash();
    m.restart();
    assert_eq!(durable(&m), before);
    assert!(m.disk.lost_ranges().is_empty());
}

#[test]
fn release_check_holds_inside_the_seven_day_hold() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(7 * DAY - HOUR);
    assert_eq!(m.release_check(f), Err(Held::Hold));
    m.advance(2 * HOUR);
    assert_eq!(m.release_check(f), Ok(()));
}

#[test]
fn release_check_holds_on_an_unsynchronised_clock() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(8 * DAY);
    m.clock_synchronised = false;
    assert_eq!(m.release_check(f), Err(Held::Unsynchronised));
}

#[test]
fn release_check_holds_until_the_grace_hour_after_a_start() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(8 * DAY);
    m.crash();
    m.restart();
    m.clock_synchronised = true;
    assert_eq!(m.release_check(f), Err(Held::Grace));
    m.advance(HOUR);
    assert_eq!(m.release_check(f), Ok(()));
}

#[test]
fn release_check_holds_a_segment_above_a_local_one_and_the_highest_sealed() {
    let mut m = store();
    let segs = segments(&m);
    m.advance(8 * DAY);
    assert_eq!(m.release_check(segs[1]), Err(Held::Order));
    assert_eq!(m.release_check(*segs.last().unwrap()), Err(Held::Order));
}

#[test]
fn release_check_holds_a_segment_no_run_names() {
    let (mut m, s) = model_with(Config::default());
    m.clock_synchronised = true;
    for _ in 0..2 {
        m.ingest(vec![num(s, T0, 1.0)]).unwrap();
        m.seal_active();
    }
    m.advance(8 * DAY);
    assert_eq!(m.release_check(segments(&m)[0]), Err(Held::NotCompacted));
}

#[test]
fn release_check_holds_when_a_holder_is_damaged() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(8 * DAY);
    let holder = m
        .disk
        .listed_at(m.disk.latest_epoch())
        .into_iter()
        .find(|h| m.disk.files[h].class != FileClass::Segment)
        .unwrap();
    m.disk.corrupt.insert(holder);
    assert_eq!(m.release_check(f), Err(Held::Uncovered));
}

#[test]
fn release_check_counts_the_hold_from_a_later_holder_publish() {
    let (mut m, s) = model_with(Config::default());
    m.clock_synchronised = true;
    for k in 0..2 {
        m.ingest(vec![num(s, T0 + k, 1.0)]).unwrap();
        m.seal_active();
    }
    m.advance(30 * DAY);
    m.compact(None).unwrap();
    let f = segments(&m)[0];
    assert_eq!(m.release_check(f), Err(Held::Hold));
    m.advance(7 * DAY);
    assert_eq!(m.release_check(f), Ok(()));
}

#[test]
fn release_check_holds_a_segment_a_lost_range_names() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(8 * DAY);
    let p = m.disk.files[&f].entries().next().unwrap().position;
    let epoch = m.disk.latest_epoch() + 1;
    m.disk.manifest.push(ManifestRecord {
        epoch,
        at: m.wall,
        op: ManifestOp::LostRange {
            from: p,
            to: p,
            identity: p,
            cause: LossCause::Corruption,
            stamp: None,
        },
    });
    // The hold also runs from the loss record (K-3 R-3), so `Hold` comes first.
    assert_eq!(m.release_check(f), Err(Held::Hold));
    assert!(m.release_holds(f).contains(&Held::Lost));
}

#[test]
fn a_live_lease_from_before_the_holders_publish_holds_the_release() {
    let (mut m, s) = model_with(Config::default());
    m.clock_synchronised = true;
    for k in 0..3 {
        m.ingest(vec![num(s, T0 + k, 1.0)]).unwrap();
        m.seal_active();
    }
    let mut r = m.lease_reader();
    m.compact(None).unwrap();
    let f = segments(&m)[0];
    let before = m.read(&r).unwrap();
    for _ in 0..(8 * 24 * 3) {
        m.advance(HOUR / 3);
        r = m.refresh_reader(&r, false);
    }
    assert_eq!(m.release_check(f), Err(Held::Lease));
    assert!(m.release().is_empty());
    assert_eq!(m.read(&r).unwrap(), before);
}

#[test]
fn a_damaged_lower_segment_on_disk_holds_every_segment_above_it() {
    let (mut m, s) = model_with(Config::default());
    m.clock_synchronised = true;
    for k in 0..4 {
        m.ingest(vec![num(s, T0 + k, 1.0)]).unwrap();
        m.seal_active();
    }
    m.compact(None).unwrap();
    let segs = segments(&m);
    m.disk.corrupt.insert(segs[0]);
    m.advance(8 * DAY);
    assert_eq!(m.release_check(segs[1]), Err(Held::Order));
    assert!(m.release().is_empty());
}

#[test]
fn a_stopped_engine_releases_nothing() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(8 * DAY);
    m.crash();
    assert_eq!(m.release_check(f), Err(Held::Down));
    assert!(m.release().is_empty());
}

#[test]
fn a_republished_holder_restarts_the_hold_from_its_latest_publish() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(8 * DAY);
    let republish = m
        .disk
        .manifest
        .iter()
        .find_map(|r| match &r.op {
            ManifestOp::Publish { added, .. }
                if !added.is_empty() && added.iter().all(|a| a.from.contains(&f)) =>
            {
                Some(r.op.clone())
            }
            _ => None,
        })
        .unwrap();
    let epoch = m.disk.latest_epoch() + 1;
    m.disk.manifest.push(ManifestRecord {
        epoch,
        at: m.wall,
        op: republish,
    });
    assert_eq!(m.release_check(f), Err(Held::Hold));
}

/// Segments 0 to 2 (series a, b, a) in one run: 4 holds series a over all three, 5 series b. Segment 3 (series a,
/// later) in a second run, so segment 2 is not the highest sealed.
fn lost_world() -> Model {
    let (mut m, a) = model_with(Config::default());
    let b = m
        .define_with(
            "plant/line-1/b",
            Kind::Gauge,
            ValueType::Number,
            "degC",
            10 * SECOND,
            SeriesOptions::expected(SECOND),
        )
        .unwrap();
    m.clock_synchronised = true;
    for k in 0..3 {
        for i in 0..3 {
            let s = if k == 1 { b } else { a };
            m.ingest(vec![num(s, T0 + k * 10 + i, 1.0)]).unwrap();
        }
        m.seal_active();
    }
    m.compact(None).unwrap();
    m.ingest(vec![num(a, T0 + 50, 1.0)]).unwrap();
    m.seal_active();
    m.compact(None).unwrap();
    m
}

fn record_lost(m: &mut Model, f: u64) {
    m.disk.corrupt.insert(FileId(f));
    let call = RecordLost {
        file: FileId(f),
        abandon_sources: true,
    };
    m.record_file_lost(call).unwrap();
}

/// `lost_world` eight days on with segments 0 and 1 gone from the disk and file 4 recorded lost.
fn abandoned() -> Model {
    let mut m = lost_world();
    m.advance(8 * DAY);
    m.disk.hot.remove(&FileId(0));
    m.disk.hot.remove(&FileId(1));
    record_lost(&mut m, 4);
    m
}

#[test]
fn a_file_scoped_loss_does_not_hold_a_local_segment() {
    let mut m = abandoned();
    m.advance(8 * DAY);
    assert!(!m.release_holds(FileId(2)).contains(&Held::Lost));
    assert_eq!(m.release_check(FileId(2)), Ok(()));
}

/// `abandoned` eight days on, with a log-scoped loss over segment 2's first position; returns that position.
fn log_loss_on_segment_2(m: &mut Model) -> Position {
    m.advance(8 * DAY);
    let p = m.disk.files[&FileId(2)].entries().next().unwrap().position;
    m.disk
        .files
        .get_mut(&FileId(4))
        .unwrap()
        .batches
        .retain(|b| b.iter().all(|e| e.position != p));
    assert!(!m.disk.file_scoped(p));
    push(
        m,
        ManifestOp::LostRange {
            from: p,
            to: p,
            identity: p,
            cause: LossCause::Corruption,
            stamp: None,
        },
    );
    p
}

fn push(m: &mut Model, op: ManifestOp) {
    let epoch = m.disk.latest_epoch() + 1;
    m.disk.manifest.push(ManifestRecord {
        epoch,
        at: m.wall,
        op,
    });
}

#[test]
fn a_log_scoped_loss_still_holds_it() {
    let mut m = abandoned();
    log_loss_on_segment_2(&mut m);
    assert!(m.release_holds(FileId(2)).contains(&Held::Lost));
}

#[test]
fn an_acknowledgement_ending_before_a_log_loss_ends_leaves_it_open() {
    let mut m = abandoned();
    let p = log_loss_on_segment_2(&mut m);
    let before = Position {
        sequence: p.sequence - 1,
        ..p
    };
    push(
        &mut m,
        ManifestOp::Acknowledge {
            losses: vec![Acknowledged {
                identity: p,
                from: before,
                to: before,
                outcome: Outcome::Operator,
            }],
            seen: Vec::new(),
        },
    );
    assert!(!m.disk.log_losses()[&p].acknowledged);
    assert!(m.release_holds(FileId(2)).contains(&Held::Lost));
}

#[test]
fn the_hold_counts_from_the_log_scoped_record_not_an_earlier_call_record_of_the_identity() {
    let mut m = abandoned();
    let identity = m
        .disk
        .manifest
        .iter()
        .find_map(|r| match r.op {
            ManifestOp::LostRange { identity, .. } => Some(identity),
            _ => None,
        })
        .unwrap();
    m.advance(8 * DAY);
    let p = m.disk.files[&FileId(2)].entries().next().unwrap().position;
    let (from, to) = (p, p);
    push(
        &mut m,
        ManifestOp::LostRange {
            from,
            to,
            identity,
            cause: LossCause::Corruption,
            stamp: None,
        },
    );
    push(
        &mut m,
        ManifestOp::Acknowledge {
            losses: vec![Acknowledged {
                identity,
                from,
                to,
                outcome: Outcome::Operator,
            }],
            seen: Vec::new(),
        },
    );
    assert!(m.disk.log_losses()[&identity].acknowledged);
    assert!(m.release_holds(FileId(2)).contains(&Held::Hold));
}

#[test]
fn a_log_scoped_range_holds_after_file_lost_calls_name_every_position_of_it() {
    let mut m = lost_world();
    m.advance(8 * DAY);
    m.disk.hot.remove(&FileId(0));
    m.disk.hot.remove(&FileId(1));
    let p = m.disk.files[&FileId(2)].entries().next().unwrap().position;
    let epoch = m.disk.latest_epoch() + 1;
    m.disk.manifest.push(ManifestRecord {
        epoch,
        at: m.wall,
        op: ManifestOp::LostRange {
            from: p,
            to: p,
            identity: p,
            cause: LossCause::Corruption,
            stamp: None,
        },
    });
    record_lost(&mut m, 4);
    m.advance(8 * DAY);
    assert!(m.disk.file_scoped(p));
    assert!(m.release_holds(FileId(2)).contains(&Held::Lost));
}

#[test]
fn a_log_scoped_range_written_just_before_a_call_is_not_taken_for_the_calls() {
    let mut m = lost_world();
    m.advance(8 * DAY);
    m.disk.hot.remove(&FileId(0));
    m.disk.hot.remove(&FileId(1));
    let p = m.disk.files[&FileId(2)].entries().next().unwrap().position;
    let epoch = m.disk.latest_epoch() + 1;
    m.disk.manifest.push(ManifestRecord {
        epoch,
        at: m.wall,
        op: ManifestOp::LostRange {
            from: p,
            to: p,
            identity: p,
            cause: LossCause::Corruption,
            stamp: None,
        },
    });
    record_lost(&mut m, 4);
    m.disk
        .files
        .get_mut(&FileId(4))
        .unwrap()
        .batches
        .iter_mut()
        .for_each(|b| b.retain(|e| e.position != p));
    m.advance(8 * DAY);
    assert!(!m.disk.file_scoped(p));
    assert!(m.release_holds(FileId(2)).contains(&Held::Lost));
}

#[test]
fn a_segment_under_a_lost_file_with_no_live_holder_is_released() {
    let mut m = abandoned();
    m.advance(8 * DAY);
    assert_eq!(m.release(), vec![FileId(2)]);
}

#[test]
fn a_segment_with_an_unheld_position_and_no_lost_file_is_uncovered() {
    let mut m = lost_world();
    m.advance(8 * DAY);
    let epoch = m.disk.latest_epoch() + 1;
    m.disk.manifest.push(ManifestRecord {
        epoch,
        at: m.wall,
        op: ManifestOp::Publish {
            added: Vec::new(),
            retired: vec![FileId(4)],
            moved: Vec::new(),
        },
    });
    assert_eq!(m.release_check(FileId(0)), Err(Held::Uncovered));
    m.advance(30 * DAY);
    assert!(m.release_holds(FileId(2)).contains(&Held::Uncovered));
}

#[test]
fn an_abandoned_segment_is_held_for_release_after_from_the_loss_record() {
    let mut m = abandoned();
    m.advance(7 * DAY - HOUR);
    assert_eq!(m.release_check(FileId(2)), Err(Held::Hold));
    m.advance(2 * HOUR);
    assert_eq!(m.release_check(FileId(2)), Ok(()));
}

#[test]
fn an_abandoned_segment_is_held_for_release_after_from_the_loss_record_across_a_restart() {
    let mut m = abandoned();
    m.crash();
    m.restart();
    m.advance(7 * DAY - HOUR);
    assert_eq!(m.release_check(FileId(2)), Err(Held::Hold));
    m.advance(2 * HOUR);
    assert_eq!(m.release_check(FileId(2)), Ok(()));
}

#[test]
fn two_lost_files_over_one_segment_hold_from_the_later_record() {
    let mut m = lost_world();
    m.advance(8 * DAY);
    m.disk.hot.remove(&FileId(0));
    record_lost(&mut m, 4);
    m.advance(DAY);
    record_lost(&mut m, 5);
    m.advance(7 * DAY - HOUR);
    assert!(m.release_holds(FileId(1)).contains(&Held::Hold));
    m.advance(2 * HOUR);
    assert_eq!(m.release_check(FileId(1)), Ok(()));
}

#[test]
fn a_damaged_file_whose_span_meets_a_segment_holds_it_though_it_has_none_of_its_positions() {
    let mut m = lost_world();
    m.advance(8 * DAY);
    let s1: Vec<_> = m.disk.files[&FileId(1)]
        .entries()
        .map(|e| e.position)
        .collect();
    assert!(
        m.disk.files[&FileId(4)]
            .entries()
            .all(|e| !s1.contains(&e.position))
    );
    m.disk.corrupt.insert(FileId(4));
    m.disk.hot.remove(&FileId(0));
    assert_eq!(m.release_check(FileId(1)), Err(Held::Uncovered));
}

#[test]
fn a_release_under_a_recorded_file_loss_is_counted() {
    let mut m = abandoned();
    assert_eq!(m.counters.released_under_file_loss, 0);
    m.advance(8 * DAY);
    m.release();
    assert_eq!(m.counters.released_under_file_loss, 1);
}

#[test]
fn release_holds_is_empty_exactly_when_the_check_passes() {
    for mut m in [lost_world(), abandoned(), store()] {
        for _ in 0..4 {
            for f in segments(&m) {
                let holds = m.release_holds(f);
                match m.release_check(f) {
                    Ok(()) => assert!(holds.is_empty()),
                    Err(h) => assert!(holds.contains(&h)),
                }
            }
            m.advance(3 * DAY);
        }
    }
}

/// `lost_world` with the merge threshold at 1, then one merge: 4, 7 (and others) retired.
fn with_retired() -> Model {
    let mut m = lost_world();
    m.config.merge_threshold = 1;
    m.merge_chunks(None).unwrap();
    assert!(!m.disk.retired().is_empty());
    m
}

#[test]
fn a_retired_input_leaves_the_disk_after_grace_on_a_store_with_no_backup() {
    let mut m = with_retired();
    m.advance(2 * HOUR);
    let want: Vec<FileId> = m.disk.retired().into_keys().collect();
    assert_eq!(m.remove_retired(), want);
    assert!(want.iter().all(|f| !m.disk.hot.contains(f)));
}

#[test]
fn a_retired_input_leaves_the_disk_after_grace_on_a_store_with_no_backup_not_before_grace() {
    let mut m = with_retired();
    assert!(m.remove_retired().is_empty());
}

#[test]
fn with_a_backup_a_retired_input_stays_until_the_merge_output_is_copied() {
    let mut m = lost_world();
    m.upload();
    m.config.merge_threshold = 1;
    m.merge_chunks(None).unwrap();
    assert!(m.disk.has_backup());
    m.advance(2 * HOUR);
    assert!(m.remove_retired().is_empty());
    m.upload();
    let want: Vec<FileId> = m.disk.retired().into_keys().collect();
    assert!(!want.is_empty());
    assert_eq!(m.remove_retired(), want);
}

#[test]
fn with_a_backup_a_segment_is_held_until_it_and_its_holders_are_copied() {
    let mut m = store();
    m.disk.cold.insert(FileId(u64::MAX));
    m.advance(3 * DAY);
    let held: Vec<FileId> = segments(&m)
        .into_iter()
        .filter(|f| m.release_holds(*f).contains(&Held::NotCopied))
        .collect();
    assert!(!held.is_empty());
    m.disk.cold.remove(&FileId(u64::MAX));
    m.upload();
    m.advance(3 * DAY);
    assert!(
        segments(&m)
            .iter()
            .all(|f| !m.release_holds(*f).contains(&Held::NotCopied))
    );
}

const C: ConsumerId = ConsumerId(1);

/// A store with segments released, all of its facts above the consumer's cursor.
fn released_store() -> (Model, SeriesId) {
    let (mut m, s) = store_of();
    m.advance(8 * DAY);
    assert!(!m.release().is_empty());
    (m, s)
}

/// §4 Resync, Replay (Q-11001, Q-8090): the consumer is live from the resync on.
#[test]
fn a_fact_committed_after_the_resync_of_a_cursor_in_a_released_segment_is_live() {
    let (mut m, s) = released_store();
    m.reconnect(C).unwrap();
    m.catch_up(C, 100).unwrap();
    let got = m.receive(C, 100).unwrap();
    assert_eq!(got.len(), 1, "the resync alone");
    let r = got[0].resync().unwrap();
    assert_eq!(
        (r.cause, r.forget_above),
        (ResyncCause::CursorBehindLog, None)
    );
    m.confirm(C, got[0].position).unwrap();
    m.ingest(vec![num(s, T0 + 100, 1.0)]).unwrap();
    m.catch_up(C, 100).unwrap();
    let after = m.poll(C, 100).unwrap();
    assert_eq!(after.len(), 1);
    assert!(!after[0].replayed);
}

/// §4 Resync, Q-12808: the resync is at the head of the first catch-up, not of the resume.
#[test]
fn a_fact_committed_between_a_resume_in_a_released_segment_and_its_first_catch_up_is_in_the_resync()
{
    let (mut m, s) = released_store();
    m.reconnect(C).unwrap();
    let covered = m.ingest(vec![num(s, T0 + 100, 1.0)]).unwrap().positions[0];
    m.catch_up(C, 100).unwrap();
    let got = m.receive(C, 100).unwrap();
    assert_eq!(got.len(), 1, "the resync alone");
    assert_eq!(got[0].resync().unwrap().cause, ResyncCause::CursorBehindLog);
    assert_eq!(got[0].position, covered);
}

/// Q-8090: no fact from the kept part either.
#[test]
fn a_consumer_started_in_a_released_segment_is_sent_a_resync_and_no_replay() {
    let (mut m, _) = released_store();
    m.start_consumer(C, Start::Time(0)).unwrap();
    m.catch_up(C, 100).unwrap();
    let got = m.receive(C, 100).unwrap();
    assert_eq!(got.len(), 1, "the resync alone");
    let r = got[0].resync().unwrap();
    assert_eq!(
        (r.cause, r.forget_above),
        (ResyncCause::CursorBehindLog, None)
    );
}

/// A run that stops between two segments leaves the higher ones for the next.
#[test]
fn a_release_of_at_most_one_segment_frees_the_lowest() {
    let mut m = store();
    let segs = segments(&m);
    m.advance(8 * DAY);
    assert_eq!(m.release_at_most(1), segs[..1].to_vec());
    assert_eq!(m.release(), segs[1..segs.len() - 1].to_vec());
}
