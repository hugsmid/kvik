//! Self-repair through the public interface on the in-memory backend (spec §8 Self-repair, Q-12748). The replay of the
//! model's histories is `kvik/src/backend/repair_tests.rs`.

mod common;

use std::time::Duration;

use common::{at, block_on, config};
use kvik::env::ManualClock;
use kvik::{
    Alert, Closed, CorruptionId, Health, Kind, LossKind, LossState, ModelFault, Position, Reading,
    Reason, RepairConfig, Select, SeriesSpec, Start, Store, StoreConfig, Value, ValueType,
    WriteError,
};

const HOUR: Duration = Duration::from_secs(60 * 60);
const WAIT: Duration = Duration::from_secs(24 * 60 * 60);
const RESEND_ENDED: LossState = LossState::Closed(Closed::ResendEnded);

/// A stopped store of three batches of one fact, and their positions.
fn three_batches(name: &str) -> (StoreConfig, ManualClock, [Position; 3]) {
    let clock = ManualClock::new(common::start());
    let config = config(&format!("self-repair/{name}"), &clock);
    let s = block_on(Store::open(config.clone())).unwrap();
    let value = ValueType::F64;
    let spec = SeriesSpec::new("plant/line-1/power", Kind::Gauge { value }, "W");
    let id = block_on(s.define_series(spec)).unwrap();
    let positions = [0, 1, 2].map(|i| {
        let ack = block_on(s.emit(&[Reading::new(id, at(i), Value::F64(1.0))])).unwrap();
        ack.last().unwrap()
    });
    block_on(s.shutdown()).unwrap();
    (config, clock, positions)
}

/// A store whose second batch is lost, and its position; the clock stands at the record of the loss.
fn damaged(name: &str) -> (Store, StoreConfig, ManualClock, Position) {
    let (config, clock, positions) = three_batches(name);
    let lost = positions[1];
    assert!(kvik::model_fault(&config.dir, ModelFault::Damage(lost)));
    let s = block_on(Store::open(config.clone())).unwrap();
    (s, config, clock, lost)
}

fn reopen(s: &Store, config: &StoreConfig) -> Store {
    block_on(s.shutdown()).unwrap();
    block_on(Store::open(config.clone())).unwrap()
}

fn state(s: &Store) -> LossState {
    let losses = s.losses();
    assert_eq!(losses.len(), 1, "{losses:?}");
    losses[0].state.unwrap()
}

#[test]
fn a_damaged_batch_is_offered_for_resend_and_closes_at_the_first_tick_after_the_wait() {
    let (s, _, clock, lost) = damaged("wait");
    let r = s.repairs().next().unwrap();
    assert_eq!((r.identity, r.first, r.last), (lost, lost, lost));
    assert_eq!(state(&s), LossState::AwaitingResend { until: r.until });
    clock.advance(WAIT - Duration::from_secs(1));
    s.tick().unwrap();
    assert!(matches!(s.health(), Health::Degraded { .. }));
    clock.advance(Duration::from_secs(1));
    assert_eq!(s.repairs().next(), None);
    assert_ne!(state(&s), RESEND_ENDED);
    s.tick().unwrap();
    assert_eq!(state(&s), RESEND_ENDED);
    assert!(matches!(s.health(), Health::Ok));
}

#[test]
fn a_loss_past_its_wait_closes_at_the_next_open() {
    let (s, config, clock, _) = damaged("open");
    clock.advance(WAIT);
    assert_ne!(state(&s), RESEND_ENDED);
    let s = reopen(&s, &config);
    assert_eq!(state(&s), RESEND_ENDED);
}

#[test]
fn repairs_yields_an_open_request_once_and_again_after_a_reopen() {
    let (s, config, _, lost) = damaged("once");
    let mut repairs = s.repairs();
    let first = repairs.next().unwrap();
    assert_eq!(first.identity, lost);
    assert_eq!(repairs.next(), None);
    let s = reopen(&s, &config);
    let mut repairs = s.repairs();
    assert_eq!(repairs.next(), Some(first));
    block_on(s.repair_done(lost)).unwrap();
    assert_eq!(state(&s), RESEND_ENDED);
    assert_eq!(repairs.next(), None);
}

#[test]
fn a_changed_repair_setting_applies_at_the_next_open() {
    let (s, config, clock, _) = damaged("setting");
    clock.advance(HOUR);
    let suspect = |s: &Store| {
        s.attention()
            .iter()
            .any(|a| matches!(a, Alert::StorageSuspect { corruptions: 1, .. }))
    };
    assert!(!suspect(&s));
    let repair = RepairConfig::default().resend_wait(HOUR).suspect_after(1);
    let s = reopen(&s, &config.clone().repair(repair));
    assert_eq!(state(&s), RESEND_ENDED);
    assert!(suspect(&s) && suspect_reason(&s.health()) && suspect_reason(&s.reader().health()));
    let s = reopen(&s, &config);
    assert!(!suspect(&s));
}

fn suspect_reason(h: &Health) -> bool {
    matches!(h, Health::Degraded { reasons }
        if reasons.iter().any(|r| matches!(r, Reason::StorageSuspect { corruptions: 1, .. })))
}

#[test]
fn repair_done_and_the_acknowledgements_are_refused_after_close() {
    let (s, _, _, lost) = damaged("closed");
    block_on(s.shutdown()).unwrap();
    for refused in [
        block_on(s.repair_done(lost)),
        block_on(s.acknowledge_losses(&[lost])),
        block_on(s.acknowledge_corruptions(&[CorruptionId::Range(lost)])),
    ] {
        assert!(matches!(refused, Err(WriteError::Closed)), "{refused:?}");
    }
}

#[test]
fn acknowledging_a_corruption_ends_its_alert_and_changes_no_state() {
    let (s, _, _, lost) = damaged("seen");
    let [Alert::Corruption(c)] = &s.attention()[..] else {
        panic!("{:?}", s.attention());
    };
    assert_eq!((c.id, c.loss), (CorruptionId::Range(lost), Some(lost)));
    let before = s.losses();
    block_on(s.acknowledge_corruptions(&[c.id])).unwrap();
    assert!(s.attention().is_empty());
    assert_eq!(s.losses(), before);
    assert!(matches!(s.health(), Health::Degraded { .. }));
}

#[test]
fn an_in_memory_store_never_alerts_backup_failed() {
    let (config, clock, _) = three_batches("backup");
    let s = block_on(Store::open(config)).unwrap();
    clock.advance(WAIT);
    s.tick().unwrap();
    assert!(!s.stats().backup.attached);
    assert!(s.attention().is_empty());
}

#[test]
fn a_lost_cursor_file_is_a_possible_loss_naming_its_consumer() {
    let (config, _, _) = three_batches("cursor");
    let s = block_on(Store::open(config.clone())).unwrap();
    drop(block_on(s.consumer("watch", Start::Now, Select::None)).unwrap());
    block_on(s.shutdown()).unwrap();
    for fault in [
        ModelFault::PowerLoss,
        ModelFault::LoseCursorFile("watch".into()),
    ] {
        assert!(kvik::model_fault(&config.dir, fault));
    }
    let s = block_on(Store::open(config)).unwrap();
    let losses = s.losses();
    assert_eq!(losses.len(), 1, "{losses:?}");
    assert_eq!(
        (losses[0].kind, losses[0].state),
        (LossKind::PossibleLoss, None)
    );
    assert_eq!(losses[0].cursors_missing, ["watch"]);
    assert!(matches!(s.health(), Health::Ok));
}
