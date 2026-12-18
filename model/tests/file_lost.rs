//! Recording a compacted file lost on a store with no backup (RX3b; `release-under-file-loss-2` 3.2, L-1 to L-9,
//! W-a to W-c, M-2 to M-4).

mod common;

use common::*;
use kvik_model::engine::{
    Abandoned, Config, ConsumerDecl, ConsumerId, Error, FileId, LostRefusal, Model, RecordLost,
    Selection,
};
use kvik_model::registry::SeriesOptions;
use kvik_model::types::{HOUR, Kind, Reading, SECOND, SeriesId, ValueType};

const DAY: i64 = 24 * HOUR;

fn series(m: &mut Model, name: &str) -> SeriesId {
    m.define_with(
        name,
        Kind::Gauge,
        ValueType::Number,
        "degC",
        10 * SECOND,
        SeriesOptions::expected(SECOND),
    )
    .unwrap()
}

/// Segments 0 to 2 (series a, b, a), one run: 3 (definitions), 4 (series a over all three), 5 (series b).
fn one_run() -> Model {
    one_run_with().0
}

fn one_run_with() -> (Model, SeriesId, SeriesId) {
    let consumer = ConsumerDecl {
        id: ConsumerId(1),
        selection: Selection::All,
        capacity: 100,
    };
    let cfg = Config {
        merge_threshold: 1,
        ..Config::default()
    };
    let mut m = Model::new(cfg, vec![consumer], T0 + HOUR);
    let a = series(&mut m, "plant/line-1/a");
    let b = series(&mut m, "plant/line-1/b");
    m.clock_synchronised = true;
    for k in 0..3 {
        for i in 0..3 {
            let s = if k == 1 { b } else { a };
            m.ingest(vec![Reading::num(s, T0 + k * 10 + i, 1.0)])
                .unwrap();
        }
        m.seal_active();
    }
    m.compact(None).unwrap();
    (m, a, b)
}

/// `one_run`, then segment 6 and run 7, 8, then merges: 9, 10 retire 4 and 7; 11 retires 5 and 8.
fn merged() -> Model {
    let (mut m, a, b) = one_run_with();
    m.ingest(vec![Reading::num(a, T0 + 2, 2.0)]).unwrap();
    m.ingest(vec![Reading::num(b, T0 + 100, 2.0)]).unwrap();
    m.seal_active();
    m.compact(None).unwrap();
    assert_eq!(m.merge_chunks(None).unwrap(), ids_of(&[9, 10, 11]));
    m
}

fn ids_of(n: &[u64]) -> Vec<FileId> {
    n.iter().map(|k| FileId(*k)).collect()
}

/// `one_run` with segments 0 and 1 released.
fn released() -> Model {
    let mut m = one_run();
    m.advance(8 * DAY);
    assert_eq!(m.release(), ids_of(&[0, 1]));
    m
}

fn record(m: &mut Model, f: u64, abandon: bool) -> Result<Abandoned, Error> {
    m.disk.corrupt.insert(FileId(f));
    m.record_file_lost(RecordLost {
        file: FileId(f),
        abandon_sources: abandon,
    })
}

fn refused(r: LostRefusal) -> Result<Abandoned, Error> {
    Err(Error::LostRefused(r))
}

fn gone(m: &mut Model, n: &[u64]) {
    for f in ids_of(n) {
        m.disk.hot.remove(&f);
    }
}

#[test]
fn a_file_already_lost_writes_nothing() {
    let mut m = released();
    record(&mut m, 4, true).unwrap();
    let len = m.disk.manifest.len();
    assert_eq!(record(&mut m, 4, false), Ok(Abandoned::default()));
    assert_eq!(m.lost_check(FileId(4), false), Ok(Abandoned::default()));
    assert_eq!(m.disk.manifest.len(), len);
}

#[test]
fn a_segment_or_unlisted_file_is_not_compacted() {
    let mut m = merged();
    for f in [0, 4, 99] {
        assert_eq!(
            m.lost_check(FileId(f), true),
            Err(LostRefusal::NotCompacted)
        );
        assert_eq!(record(&mut m, f, true), refused(LostRefusal::NotCompacted));
    }
}

#[test]
fn a_file_that_reads_clean_is_refused() {
    let mut m = released();
    let r = RecordLost {
        file: FileId(4),
        abandon_sources: true,
    };
    let len = m.disk.manifest.len();
    assert!(m.lost_check(FileId(4), true).is_ok());
    assert_eq!(m.record_file_lost(r), refused(LostRefusal::ReadsClean));
    assert_eq!(m.disk.manifest.len(), len);
}

#[test]
fn a_file_spanning_generations_is_unsupported() {
    let mut m = released();
    let f = m.disk.files.get_mut(&FileId(4)).unwrap();
    let mut e = f.batches[0][0].clone();
    e.position.generation += 1;
    f.batches.push(vec![e]);
    assert_eq!(
        record(&mut m, 4, true),
        refused(LostRefusal::RangeUnsupported)
    );
}

#[test]
fn a_local_segment_over_the_range_refuses_log_holds() {
    let mut m = one_run();
    assert_eq!(
        record(&mut m, 4, false),
        refused(LostRefusal::LogHolds(FileId(0)))
    );
}

#[test]
fn a_retired_input_on_disk_refuses_inputs_held() {
    let mut m = merged();
    assert_eq!(
        record(&mut m, 9, false),
        refused(LostRefusal::InputsHeld(FileId(4)))
    );
}

#[test]
fn a_healthy_file_outside_the_run_refuses_file_holds() {
    let mut m = merged();
    gone(&mut m, &[0, 1, 2, 6, 4, 7]);
    assert_eq!(
        record(&mut m, 9, false),
        refused(LostRefusal::FileHolds(FileId(11)))
    );
    m.disk.quarantined.insert(FileId(11));
    assert!(record(&mut m, 9, false).is_ok());
}

#[test]
fn a_sibling_of_the_run_does_not_refuse() {
    let mut m = released();
    assert!(m.disk.meets(FileId(5), m.disk.span(FileId(4)).unwrap()));
    let out = record(&mut m, 4, true).unwrap();
    assert_eq!(out.segments, ids_of(&[2]));
}

#[test]
fn the_first_refusal_follows_inputs_then_log_then_file() {
    let mut m = merged();
    assert_eq!(
        m.lost_check(FileId(9), false),
        Err(LostRefusal::InputsHeld(FileId(4)))
    );
    gone(&mut m, &[4, 7]);
    assert_eq!(
        m.lost_check(FileId(9), false),
        Err(LostRefusal::LogHolds(FileId(0)))
    );
    gone(&mut m, &[0, 1, 2, 6]);
    assert_eq!(
        m.lost_check(FileId(9), false),
        Err(LostRefusal::FileHolds(FileId(11)))
    );
}

#[test]
fn abandon_passes_log_holds_when_an_input_segment_is_released() {
    let mut m = released();
    assert_eq!(
        m.lost_check(FileId(4), false),
        Err(LostRefusal::LogHolds(FileId(2)))
    );
    let out = record(&mut m, 4, true).unwrap();
    assert_eq!(out.segments, ids_of(&[2]));
}

#[test]
fn abandon_passes_inputs_held_when_an_input_file_is_gone() {
    let mut m = merged();
    gone(&mut m, &[4]);
    m.disk.quarantined.insert(FileId(11));
    assert_eq!(
        m.lost_check(FileId(9), false),
        Err(LostRefusal::InputsHeld(FileId(7)))
    );
    let out = record(&mut m, 9, true).unwrap();
    assert_eq!(out.kept_inputs, ids_of(&[7]));
}

#[test]
fn abandon_passes_with_every_segment_local_and_nothing_released() {
    let mut m = merged();
    gone(&mut m, &[4, 7]);
    m.disk.quarantined.insert(FileId(11));
    assert!(m.released_segments().is_empty());
    let out = record(&mut m, 9, true).unwrap();
    assert_eq!(out.segments, ids_of(&[0, 1, 2, 6]));
}

#[test]
fn abandon_changes_nothing_when_every_input_is_present() {
    let m = one_run();
    let want = Err(LostRefusal::LogHolds(FileId(0)));
    assert_eq!(m.lost_check(FileId(4), true), want);
    assert_eq!(m.lost_check(FileId(4), false), want);
    let m = merged();
    let want = Err(LostRefusal::InputsHeld(FileId(4)));
    assert_eq!(m.lost_check(FileId(9), true), want);
    assert_eq!(m.lost_check(FileId(9), false), want);
}

#[test]
fn abandon_never_passes_file_holds() {
    let mut m = merged();
    gone(&mut m, &[4, 7]);
    assert_eq!(
        m.lost_check(FileId(9), true),
        Err(LostRefusal::FileHolds(FileId(11)))
    );
    gone(&mut m, &[0, 1, 2, 6]);
    for abandon in [false, true] {
        assert_eq!(
            m.lost_check(FileId(9), abandon),
            Err(LostRefusal::FileHolds(FileId(11)))
        );
    }
}

#[test]
fn the_report_lists_every_abandoned_segment_and_kept_input() {
    let mut m = merged();
    gone(&mut m, &[4, 1]);
    m.disk.quarantined.insert(FileId(11));
    let want = Abandoned {
        segments: ids_of(&[0, 2, 6]),
        kept_inputs: ids_of(&[7]),
    };
    assert_eq!(record(&mut m, 9, true), Ok(want));
}

#[test]
fn the_preview_matches_the_call_and_writes_nothing() {
    let mut m = released();
    m.disk.corrupt.insert(FileId(4));
    let len = m.disk.manifest.len();
    let preview = m.lost_check(FileId(4), true);
    assert_eq!(m.disk.manifest.len(), len);
    assert_eq!(
        record(&mut m, 4, true).map_err(|_| ()),
        preview.map_err(|_| ())
    );
}

#[test]
fn a_recorded_file_names_every_position_and_is_no_longer_listed() {
    let mut m = released();
    let mine: Vec<_> = m.disk.files[&FileId(4)]
        .entries()
        .map(|e| e.position)
        .collect();
    let before = durable(&m);
    record(&mut m, 4, true).unwrap();
    assert!(
        mine.iter()
            .all(|p| m.disk.is_lost(*p) && m.disk.file_scoped(*p))
    );
    assert!(!m.disk.listed_at(m.disk.latest_epoch()).contains(&FileId(4)));
    let after = durable(&m);
    let others = |d: &std::collections::BTreeMap<_, _>| {
        d.iter()
            .filter(|(p, _)| !mine.contains(p))
            .map(|(p, f)| (*p, format!("{f:?}")))
            .collect::<Vec<_>>()
    };
    assert_eq!(others(&after), others(&before));
}

#[test]
fn a_store_with_a_backup_records_as_before() {
    let mut m = one_run();
    m.upload();
    assert!(m.disk.has_backup());
    let len = m.disk.manifest.len();
    assert_eq!(record(&mut m, 0, false), Ok(Abandoned::default()));
    assert_eq!(record(&mut m, 4, false), Ok(Abandoned::default()));
    assert!(m.disk.listed_at(m.disk.latest_epoch()).contains(&FileId(4)));
    assert!(
        m.disk.manifest[len..]
            .iter()
            .all(|r| !matches!(r.op, kvik_model::engine::ManifestOp::Publish { .. }))
    );
}

/// File 4 recorded lost with segments released, then a copy of it that may still come (repair-85c A1.5).
fn guarded() -> Model {
    let mut m = released();
    record(&mut m, 4, true).unwrap();
    m.disk.cold.insert(FileId(4));
    m
}

/// The states of the recorded losses; file 4 holds two ranges.
fn state(m: &Model) -> Option<kvik_model::recovery::LossState> {
    let s: Vec<_> = m
        .losses()
        .into_iter()
        .filter(|l| l.recorded)
        .map(|l| l.state)
        .collect();
    assert_eq!(s.len(), 2);
    assert_eq!(s[0], s[1]);
    s[0]
}

#[test]
fn the_wait_does_not_close_a_loss_whose_copy_may_still_answer() {
    use kvik_model::recovery::LossState;
    let mut m = guarded();
    m.advance(2 * DAY);
    assert_eq!(m.repair(), Ok(0));
    assert_eq!(state(&m), Some(LossState::AwaitingOperator));
}

#[test]
fn repair_done_does_not_close_a_loss_whose_copy_may_still_answer() {
    use kvik_model::recovery::LossState;
    let mut m = guarded();
    for l in m.losses().into_iter().filter(|l| l.recorded) {
        m.repair_done(l.identity).unwrap();
    }
    assert_eq!(state(&m), Some(LossState::AwaitingOperator));
    assert_eq!(m.repair(), Ok(0));
}

#[test]
fn a_guarded_loss_closes_once_its_copy_is_judged_lost() {
    use kvik_model::recovery::{LossState, Outcome};
    let mut m = guarded();
    m.advance(2 * DAY);
    assert_eq!(m.repair(), Ok(0));
    m.disk.cold.remove(&FileId(4));
    assert_eq!(m.repair(), Ok(2));
    assert_eq!(state(&m), Some(LossState::Closed(Outcome::ResendEnded)));
}

#[test]
fn the_operator_closes_a_guarded_loss() {
    use kvik_model::recovery::{LossState, Outcome};
    let mut m = guarded();
    m.advance(2 * DAY);
    let ids: Vec<_> = m
        .losses()
        .into_iter()
        .filter(|l| l.recorded)
        .map(|l| l.identity)
        .collect();
    m.acknowledge_losses(&ids).unwrap();
    assert_eq!(state(&m), Some(LossState::Closed(Outcome::Operator)));
    assert_eq!(m.repair(), Ok(0));
}
