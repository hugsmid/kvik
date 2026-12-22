//! A sealed segment whose every position is recorded lost is withdrawn (`format.md` A.14 `0x2B`; Q-13009, Q-13086).

use kvik_model::engine::{Config, Held, NotWithdrawn};

use super::*;

/// Segments of three facts: the middle one damaged with no copy and recorded lost.
fn middle_lost() -> (Model, [FileId; 3], Vec<Position>) {
    let (mut m, s) = store(RepairConfig::default());
    let (a, _) = sealed_facts(&mut m, s);
    let (b, p) = sealed_facts(&mut m, s);
    let (c, _) = sealed_facts(&mut m, s);
    m.corrupt_hot(b);
    assert_eq!(m.scrub(), vec![b]);
    (m, [a, b, c], p)
}

fn listed(m: &Model, f: FileId) -> bool {
    m.disk.listed_at(m.disk.latest_epoch()).contains(&f)
}

#[test]
fn a_segment_whose_every_position_is_recorded_lost_is_withdrawn_and_compaction_and_release_go_on() {
    let (mut m, [a, b, c], p) = middle_lost();
    let id = finding(&m, b);
    let before = m.disk.latest_epoch();
    m.withdraw(b).unwrap();
    assert_eq!(m.withdraw(b), Err(NotWithdrawn::NotLost), "once");
    assert!(!listed(&m, b) && m.disk.listed_at(before).contains(&b));
    assert!(m.disk.quarantined.is_empty() && !m.disk.hot.contains(&b));
    assert_eq!(m.attention(), vec![Alert::Corruption(id)], "unseen still");
    assert!(!m.disk.upload_queue().contains(&b));

    let outputs = m.compact(None).unwrap();
    assert!(!outputs.is_empty());
    let compacted = m.disk.compacted_segments();
    assert!(compacted.contains(&a) && compacted.contains(&c) && !compacted.contains(&b));
    assert_eq!(m.withdraw(a), Err(NotWithdrawn::NotLost), "readable");
    assert!(!held(&m, &p));

    m.seal_active();
    m.acknowledge_losses(&[p[0]]).unwrap();
    m.advance(Config::default().release_after + DAY);
    assert_eq!(m.release_check(b), Err(Held::NotCompacted));
    let held = m.release_holds(c);
    assert!(
        held.iter().all(|h| *h == Held::Order),
        "only the lower segments not yet released: {held:?}"
    );
    let released = m.release();
    assert!(
        released.contains(&a) && !released.contains(&b),
        "{released:?}"
    );
    m.restart();
    assert!(!listed(&m, b));
    assert_eq!(m.losses().len(), 1);
}

/// Held by its order only while the lost segment stays in the log.
#[test]
fn a_segment_above_a_lost_one_is_released_only_once_the_lost_one_is_withdrawn() {
    for withdraw in [false, true] {
        let (mut m, [_, b, c], p) = middle_lost();
        if withdraw {
            m.withdraw(b).unwrap();
        }
        m.compact(None).unwrap();
        sealed_facts_above(&mut m);
        m.acknowledge_losses(&[p[0]]).unwrap();
        m.advance(Config::default().release_after + DAY);
        let released = m.release();
        assert_eq!(released.contains(&c), withdraw, "{released:?}");
    }
}

/// One more sealed segment, so that the ones below are not the highest.
fn sealed_facts_above(m: &mut Model) -> FileId {
    let s = m
        .define(
            "plant/line-1/flow",
            Kind::Gauge,
            ValueType::Number,
            "m3/h",
            10 * SECOND,
        )
        .unwrap();
    sealed_facts(m, s).0
}

#[test]
fn a_withdrawal_is_refused_while_a_position_is_unrecorded_or_a_copy_may_come() {
    let (mut m, s) = store(RepairConfig::default());
    let (f, p) = sealed_facts(&mut m, s);
    assert_eq!(m.withdraw(f), Err(NotWithdrawn::NotLost), "it reads clean");
    m.corrupt_hot(f);
    let records = m.disk.manifest.clone();
    assert_eq!(m.withdraw(f), Err(NotWithdrawn::Unrecorded(p[0])));
    let lost = |from: Position, to: Position, epoch| ManifestRecord {
        epoch,
        at: 0,
        op: ManifestOp::LostRange {
            from,
            to,
            identity: from,
            cause: LossCause::Corruption,
            stamp: None,
        },
    };
    let e = m.disk.latest_epoch();
    m.disk.manifest.push(lost(p[0], p[0], e + 1));
    m.disk.manifest.push(lost(p[2], p[2], e + 2));
    assert_eq!(m.withdraw(f), Err(NotWithdrawn::Unrecorded(p[1])));
    m.disk.manifest.push(lost(p[1], p[1], e + 3));
    m.clone().withdraw(f).unwrap();
    m.disk.manifest = records;
    m.scrub();
    m.crash();
    assert_eq!(m.withdraw(f), Err(NotWithdrawn::Down));

    // Its object may answer again until the lost-object rule has spoken.
    let (mut m, s) = store(RepairConfig::default());
    let (f, _) = sealed_facts(&mut m, s);
    m.upload();
    m.corrupt_hot(f);
    m.lose_object(f);
    m.scrub();
    for _ in 0..3 {
        assert_eq!(m.withdraw(f), Err(NotWithdrawn::CopyMayCome));
        m.check_bucket().unwrap();
        m.advance(5 * MINUTE);
    }
    m.withdraw(f).unwrap();
    // An object found later is no copy of a listed file: nothing is restored from it.
    m.find_object(f);
    m.check_bucket().unwrap();
    assert!(!m.restore_file(f));
    assert!(!listed(&m, f));
    assert!(
        !m.losses()
            .iter()
            .any(|l| matches!(l.state, Some(LossState::Closed(Outcome::Restored(_)))))
    );
}

#[test]
fn a_segment_a_compacted_file_names_is_not_withdrawn() {
    let (mut m, s) = store(RepairConfig::default());
    let (f, _) = sealed_facts(&mut m, s);
    m.compact(None).unwrap();
    m.corrupt_hot(f);
    m.scrub();
    assert_eq!(m.withdraw(f), Err(NotWithdrawn::Compacted));
}

#[test]
fn the_losses_are_the_same_before_and_after_a_withdrawal() {
    let (mut m, [_, b, _], _) = middle_lost();
    let facts = |m: &Model| {
        m.facts()
            .unwrap()
            .iter()
            .map(|f| f.position)
            .collect::<Vec<_>>()
    };
    let before = (m.losses(), m.disk.lost_ranges(), facts(&m), m.corruptions());
    let requests = m.resend_requests();
    m.withdraw(b).unwrap();
    assert_eq!(
        before,
        (m.losses(), m.disk.lost_ranges(), facts(&m), m.corruptions())
    );
    assert_eq!(m.resend_requests(), requests);
    m.restart();
    assert_eq!((before.0, before.1), (m.losses(), m.disk.lost_ranges()));
}
