//! The corruption count, `StorageSuspect` and `Fault` (repair-85c 2.7, I-13; `spec.md` §8 Attention).

use super::*;
use crate::durable::reader::DurableReader;
use crate::error::Fault;
use crate::time::Span;
use kvik_files::record::Rebuild;

pub(super) const DAY: Duration = Duration::from_secs(24 * 3600);

pub(super) fn on_clock(name: &str, repair: RepairConfig) -> (Rig, ManualClock) {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut r = rig(name, false);
    r.config.env = Env::test(clock.clone());
    r.config.env.fs = Arc::new(r.fs.clone());
    r.config.repair = repair;
    (r, clock)
}

pub(super) fn append(w: &Writer, body: Body) -> u64 {
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let mut d = slot.wait().unwrap();
    d.append(body, w.env.clock.wall().0).unwrap()
}

/// A finding of a file no loss names.
fn finding(w: &Writer, file_id: u64) -> CorruptionId {
    let epoch = append(w, quarantined(&file(file_id)));
    CorruptionId::File {
        kind: kind::COMPACTED,
        file_id,
        epoch: Some(epoch),
    }
}

fn suspect_alert(alerts: &[Alert]) -> Option<(u32, Span)> {
    alerts.iter().find_map(|a| match a {
        Alert::StorageSuspect {
            corruptions,
            within,
        } => Some((*corruptions, *within)),
        _ => None,
    })
}

fn suspect_reason(h: &Health) -> Option<(u32, Span)> {
    let Health::Degraded { reasons } = h else {
        return None;
    };
    reasons.iter().find_map(|r| match r {
        Reason::StorageSuspect {
            corruptions,
            within,
        } => Some((*corruptions, *within)),
        _ => None,
    })
}

fn within(d: Duration) -> Span {
    Span::try_from(d).unwrap()
}

pub(super) fn listed(file_id: u64, first: u64, last: u64) -> FileDescription {
    FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        generation: 0,
        file_id,
        range: Some(((0, first), (0, last))),
        hash: [3; 32],
        inputs: Vec::new(),
    }
}

fn caused(body: Body, cause: LossCause, extends: bool) -> Body {
    let Body::LostRange(l) = body else {
        unreachable!()
    };
    Body::LostRange(LostRange {
        cause,
        extends,
        ..l
    })
}

fn grown(identity: u64, first: u64, last: u64) -> Body {
    caused(log_lost(identity, first, last), LossCause::Corruption, true)
}

fn count(acks: &Acks) -> Option<u32> {
    let c = RepairConfig::default().suspect_after(1);
    acks.suspect(&c, 2_000).map(|(n, _)| n)
}

fn ids(acks: &Acks) -> Vec<(CorruptionId, Option<Position>)> {
    acks.corruptions
        .iter()
        .map(|(_, _, r)| (r.id, r.loss))
        .collect()
}

#[test]
fn a_restart_counts_each_corruption_once() {
    let (r, _) = on_clock("count", RepairConfig::default());
    let (w, identity) = recorded_loss(&r);
    finding(&w, 900);
    let two = Some((2, within(30 * DAY)));
    assert_eq!(suspect_alert(&w.attention()), two);
    let w = reopen(&r, w);
    assert_eq!(suspect_alert(&w.attention()), two);
    let (first, last) = {
        let l = &data_lost(&w)[0];
        (l.first.unwrap().sequence, l.last.unwrap().sequence)
    };
    append(&w, grown(identity.sequence, first, last + 1));
    assert_eq!(suspect_alert(&w.attention()), two);
    let w = reopen(&r, w);
    assert_eq!(suspect_alert(&w.attention()), two);
    w.shutdown().unwrap();
}

#[test]
fn two_corruptions_in_the_window_make_the_storage_suspect_seen_or_not() {
    let (r, _) = on_clock("seen-or-not", RepairConfig::default());
    let w = Writer::open(&r.config).unwrap();
    let a = finding(&w, 900);
    assert_eq!(suspect_alert(&w.attention()), None);
    let b = finding(&w, 901);
    let two = Some((2, within(30 * DAY)));
    assert_eq!(suspect_alert(&w.attention()), two);
    w.acknowledge_corruptions(&[a, b]).unwrap();
    let alerts = w.attention();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(suspect_alert(&alerts), two);
    w.shutdown().unwrap();
}

#[test]
fn a_corruption_older_than_the_window_does_not_count() {
    let (r, clock) = on_clock("window", RepairConfig::default().suspect_within(DAY));
    let w = Writer::open(&r.config).unwrap();
    finding(&w, 900);
    clock.advance(DAY);
    finding(&w, 901);
    assert_eq!(suspect_alert(&w.attention()), Some((2, within(DAY))));
    clock.advance(Duration::from_nanos(1));
    assert_eq!(suspect_alert(&w.attention()), None);
    assert_eq!(w.attention().len(), 2, "each still alerts");
    w.shutdown().unwrap();
}

#[test]
fn a_corruption_dated_ahead_of_the_clock_counts_no_longer_than_the_window() {
    let (r, clock) = on_clock("ahead", RepairConfig::default().suspect_within(DAY));
    let w = Writer::open(&r.config).unwrap();
    for file_id in [900, 901] {
        let body = quarantined(&file(file_id));
        let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
        let ahead = w.env.clock.wall().0 + 10 * within(DAY).0;
        slot.wait().unwrap().append(body, ahead).unwrap();
    }
    assert_eq!(suspect_alert(&w.attention()), None);
    clock.advance(9 * DAY);
    assert_eq!(suspect_alert(&w.attention()), Some((2, within(DAY))));
    clock.advance(2 * DAY + Duration::from_nanos(1));
    assert_eq!(suspect_alert(&w.attention()), None);
    w.shutdown().unwrap();
}

#[test]
fn storage_suspect_degrades_health_and_a_corruption_alert_alone_does_not() {
    let (r, _) = on_clock("health", RepairConfig::default());
    let w = Writer::open(&r.config).unwrap();
    finding(&w, 900);
    assert_eq!(w.attention().len(), 1);
    assert!(matches!(w.health(), Health::Ok), "{:?}", w.health());
    finding(&w, 901);
    let h = w.health();
    assert_eq!(suspect_reason(&h), Some((2, within(30 * DAY))));
    assert!(h.needs_attention());
    w.shutdown().unwrap();
}

#[test]
fn a_reader_process_reports_storage_suspect_from_its_own_config() {
    let (r, _) = on_clock("reader-suspect", RepairConfig::default().suspect_after(3));
    let w = Writer::open(&r.config).unwrap();
    finding(&w, 900);
    finding(&w, 901);
    fault(&w);
    let reader = |repair: RepairConfig| {
        DurableReader::open(&r.dir, &r.config.env, Duration::from_secs(1), DAY)
            .unwrap()
            .with_repair(repair)
    };
    let own = reader(RepairConfig::default());
    let alerts = own.attention();
    assert_eq!(suspect_alert(&alerts), Some((2, within(30 * DAY))));
    assert_eq!(alerts.len(), 3, "a reader knows no fault: {alerts:?}");
    assert!(own.suspect().is_some());
    let as_writer = reader(RepairConfig::default().suspect_after(3));
    assert_eq!(suspect_alert(&as_writer.attention()), None);
    assert!(as_writer.suspect().is_none());
    let config = crate::ReaderConfig::new(&r.dir).env(r.config.env.clone());
    let h = crate::Reader::open(config).unwrap().health();
    assert_eq!(suspect_reason(&h), Some((2, within(30 * DAY))));
}

#[test]
fn a_truncated_tail_is_no_corruption() {
    let torn = caused(log_lost(1, 1, 5), LossCause::TruncatedTail, false);
    let acks = acks_of(std::slice::from_ref(&torn));
    assert_eq!(count(&acks), None);
    assert!(acks.alerts().is_empty());
    let (losses, seen) = acks.acknowledging(&report(Position::new(0, 1)));
    assert_eq!((losses.len(), seen), (1, Vec::new()));
    let acks = acks_of(&[torn, log_lost(7, 7, 9)]);
    assert_eq!(ids(&acks).len(), 1);
}

#[test]
fn a_rebuilt_manifest_record_is_dated_by_its_rebuild() {
    let rebuilt = |presumed_epoch| {
        Body::Rebuild(Rebuild {
            presumed_epoch,
            last_valid_before: 1,
            files_found: 0,
            losses_restated: 0,
            floors: Vec::new(),
            identities_rebuilt: 0,
            gaps: Vec::new(),
        })
    };
    let acks = acks_of(&[Body::Empty, rebuilt(2)]);
    let [Alert::Corruption(c)] = &acks.alerts()[..] else {
        panic!("{:?}", acks.alerts());
    };
    assert_eq!(c.id, CorruptionId::ManifestRecord { epoch: 2 });
    assert_eq!(c.found_at, Timestamp(1_001));
    assert_eq!(count(&acks), Some(1));
    let seen = Body::Acknowledgement(Acknowledgement {
        rebuild: Some(2),
        ..Default::default()
    });
    let acks = acks_of(&[Body::Empty, rebuilt(2), seen]);
    assert!(acks.alerts().is_empty());
    assert_eq!(count(&acks), Some(1), "seen, and still counted");
    let acks = acks_of(&[Body::Empty, rebuilt(0)]);
    assert_eq!(count(&acks), None, "no corrupt record was met");
}

#[test]
fn a_lost_range_carried_by_a_rebuild_keeps_its_date_and_its_finding() {
    let carried = |epoch: u64, old: u64, body: Body| {
        let mut r = Record::new(epoch, 0, old as i64, body);
        r.old_epoch = Some(old);
        r
    };
    let rs = [
        carried(20, 1, Body::Sealed(vec![listed(4, 1, 9)])),
        carried(21, 2, log_lost(3, 3, 5)),
        carried(22, 3, quarantined(&listed(4, 1, 9))),
    ];
    let acks = Acks::of(&Catalogue::replay(&rs).unwrap());
    let shown: Vec<_> = acks
        .corruptions
        .iter()
        .map(|(_, _, r)| (r.id, r.found_at.0))
        .collect();
    let finding = CorruptionId::File {
        kind: kind::LOG_SEGMENT,
        file_id: 4,
        epoch: Some(3),
    };
    let range = CorruptionId::Range(Position::new(0, 3));
    assert_eq!(shown, [(finding, 3), (range, 2)], "the finding came later");
}

#[test]
fn a_quarantined_segment_and_its_lost_range_are_one_corruption() {
    let seg = listed(4, 1, 9);
    let finding = Corruption::File {
        file: seg.file_ref(),
        epoch: 2,
    };
    let id = CorruptionId::File {
        kind: kind::LOG_SEGMENT,
        file_id: 4,
        epoch: Some(2),
    };
    let lost = Position::new(0, 3);
    let mut bodies = vec![
        Body::Sealed(vec![seg.clone(), listed(5, 10, 19)]),
        quarantined(&seg),
        log_lost(3, 3, 5),
    ];
    let acks = acks_of(&bodies);
    assert_eq!(ids(&acks), [(id, Some(lost))]);
    assert_eq!(count(&acks), Some(1));
    let l = LossReport {
        first: Some(lost),
        last: Some(Position::new(0, 5)),
        ..report(lost)
    };
    let (losses, seen) = acks.acknowledging(&l);
    let own = Corruption::Loss((0, 3));
    assert_eq!(seen, [own, finding], "the loss is seen with its finding");
    for (first, last) in [(3, 7), (10, 11)] {
        bodies.push(grown(3, first, last));
        assert_eq!(ids(&acks_of(&bodies)), [(id, Some(lost))]);
    }
    bodies.push(Body::Acknowledgement(Acknowledgement {
        losses,
        seen,
        outcome: Some(OUTCOME_OPERATOR),
        ..Default::default()
    }));
    let acks = acks_of(&bodies);
    assert!(acks.alerts().is_empty(), "{:?}", acks.alerts());
    assert_eq!(count(&acks), Some(1));
    bodies.push(log_lost(12, 12, 13));
    let other = Position::new(0, 12);
    assert_eq!(
        ids(&acks_of(&bodies)),
        [(id, Some(lost)), (CorruptionId::Range(other), Some(other))],
        "another segment's loss is its own"
    );
}

/// Q-12744, Q-12749.
#[test]
fn a_loss_recorded_after_its_finding_was_seen_alerts_by_its_range_and_counts_once() {
    let seg = listed(4, 1, 9);
    let lost = Position::new(0, 3);
    let see = |seen| {
        Body::Acknowledgement(Acknowledgement {
            seen,
            ..Default::default()
        })
    };
    let mut bodies = vec![Body::Sealed(vec![seg.clone()]), quarantined(&seg)];
    let finding = ids(&acks_of(&bodies))[0].0;
    bodies.push(see(acks_of(&bodies).resolve(&[finding])));
    assert!(acks_of(&bodies).alerts().is_empty());
    bodies.push(log_lost(3, 3, 5));
    let acks = acks_of(&bodies);
    let range = CorruptionId::Range(lost);
    let alerts = acks.alerts();
    assert!(
        matches!(&alerts[..], [Alert::Corruption(c)] if c.id == range && c.loss == Some(lost)),
        "{alerts:?}"
    );
    assert_eq!(count(&acks), Some(1));
    bodies.push(see(acks.resolve(&[range])));
    let acks = acks_of(&bodies);
    assert!(acks.alerts().is_empty(), "{:?}", acks.alerts());
    assert_eq!(count(&acks), Some(1));
}

#[test]
fn a_loss_recorded_before_its_segments_finding_is_a_corruption_of_its_own() {
    let seg = listed(4, 1, 9);
    let acks = acks_of(&[
        Body::Sealed(vec![seg.clone()]),
        log_lost(3, 3, 5),
        quarantined(&seg),
    ]);
    assert_eq!(count(&acks), Some(2));
}

#[test]
fn a_growth_after_the_segments_finding_keeps_the_losss_own_corruption() {
    let seg = listed(4, 1, 9);
    let lost = Position::new(0, 3);
    let mut bodies = vec![
        Body::Sealed(vec![seg.clone()]),
        log_lost(3, 3, 5),
        quarantined(&seg),
    ];
    let finding = |epoch| CorruptionId::File {
        kind: kind::LOG_SEGMENT,
        file_id: 4,
        epoch: Some(epoch),
    };
    let own = (CorruptionId::Range(lost), Some(lost));
    assert_eq!(ids(&acks_of(&bodies)), [(finding(3), None), own]);
    for last in [5, 7] {
        bodies.push(grown(3, 3, last));
        let acks = acks_of(&bodies);
        assert_eq!(ids(&acks), [(finding(3), Some(lost)), own]);
        assert_eq!(count(&acks), Some(2));
        assert_eq!(acks.alerts().len(), 2);
    }
}

#[test]
fn a_loss_names_the_latest_finding_of_its_segment_up_to_its_last_position() {
    let seg = listed(4, 1, 9);
    let mut bodies = vec![
        Body::Sealed(vec![seg.clone()]),
        quarantined(&seg),
        quarantined(&seg),
        log_lost(9, 9, 9),
    ];
    let finding = |epoch| CorruptionId::File {
        kind: kind::LOG_SEGMENT,
        file_id: 4,
        epoch: Some(epoch),
    };
    let lost = Some(Position::new(0, 9));
    let want = [(finding(2), None), (finding(3), lost)];
    assert_eq!(ids(&acks_of(&bodies)), want);
    bodies.push(quarantined(&seg));
    let want = [want[0], want[1], (finding(5), None)];
    assert_eq!(ids(&acks_of(&bodies)), want, "found after the loss");
}

#[test]
fn a_finding_two_losses_share_names_the_last() {
    let seg = listed(4, 1, 9);
    let acks = acks_of(&[
        Body::Sealed(vec![seg.clone()]),
        quarantined(&seg),
        log_lost(3, 3, 4),
        log_lost(7, 7, 8),
    ]);
    let id = CorruptionId::File {
        kind: kind::LOG_SEGMENT,
        file_id: 4,
        epoch: Some(2),
    };
    assert_eq!(ids(&acks), [(id, Some(Position::new(0, 7)))]);
}

#[test]
fn a_file_lost_under_two_losses_is_seen_with_either() {
    let a = file(100);
    let under = |identity: u64| {
        let Body::LostRange(l) = file_lost(&a) else {
            unreachable!()
        };
        Body::LostRange(LostRange {
            identity: (0, identity),
            first: (0, identity),
            last: (0, identity),
            positions: Some(1),
            ..l
        })
    };
    let acks = acks_of(&[
        published(std::slice::from_ref(&a)),
        quarantined(&a),
        under(3),
        under(7),
    ]);
    let finding = Corruption::File {
        file: a.file_ref(),
        epoch: 2,
    };
    for i in [3, 7] {
        let (_, seen) = acks.acknowledging(&report(Position::new(0, i)));
        assert_eq!(seen, [finding], "{i}");
    }
}

pub(super) fn fault(w: &Writer) {
    *crate::durable::lock(&w.own_fault) = Some(kvik_log::writer::Fault {
        op: kvik_log::writer::FaultOp::Sync,
        path: "x".into(),
        kind: std::io::ErrorKind::Other,
        message: "x".into(),
    });
}

#[test]
fn a_fault_alerts_while_it_holds() {
    let (r, _) = on_clock("fault", RepairConfig::default());
    let w = Writer::open(&r.config).unwrap();
    assert!(w.attention().is_empty());
    fault(&w);
    let want = Alert::Fault(Fault::SyncFailed { path: "x".into() });
    assert_eq!(w.attention(), [want]);
    *crate::durable::lock(&w.own_fault) = None;
    assert!(w.attention().is_empty());
    fault(&w);
    let _ = w.shutdown();
    assert!(w.attention().is_empty(), "a closed store raises none");
}
