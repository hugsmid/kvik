//! Loss states read through a live store, a reopened one and a reader process.

use super::*;
use crate::config::{ReaderConfig, RepairAcknowledge};
use crate::health::LossState;

fn rig_clock(name: &str, job: bool, repair: RepairConfig) -> (Rig, ManualClock) {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let dir = PathBuf::from(format!("durable-unit/acks/{name}"));
    let fs = MemFs::new();
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(fs.clone());
    let mut config = StoreConfig::new(&dir, "Etc/UTC")
        .create_if_missing(true)
        .env(env)
        .log(LogConfig::default())
        .repair(repair);
    config.chunk_job = job;
    (Rig { fs, dir, config }, clock)
}

fn reader_states(r: &Rig, repair: RepairConfig) -> Vec<Option<LossState>> {
    let reader = crate::Reader::open(
        ReaderConfig::new(&r.dir)
            .env(r.config.env.clone())
            .repair(repair),
    )
    .unwrap();
    reader
        .losses()
        .into_iter()
        .filter(|l| l.kind == LossKind::DataLost)
        .map(|l| l.state)
        .collect()
}

#[test]
fn until_is_fixed_by_the_record_in_a_writer_a_reader_and_across_a_restart() {
    for job in [false, true] {
        let repair = RepairConfig::default();
        let (r, clock) = rig_clock(&format!("store-until-{job}"), job, repair);
        let (w, _) = recorded_loss(&r);
        let s0 = data_lost(&w)[0].state;
        assert!(
            matches!(s0, Some(LossState::AwaitingResend { .. })),
            "{s0:?}"
        );
        clock.advance(Duration::from_secs(3600));
        assert_eq!(data_lost(&w)[0].state, s0);
        assert_eq!(reader_states(&r, repair), vec![s0]);
        let w = reopen(&r, w);
        assert_eq!(data_lost(&w)[0].state, s0);
        w.shutdown().unwrap();
    }
}

#[test]
fn a_manual_writer_and_a_reader_given_its_keys_report_awaiting_operator() {
    let repair = RepairConfig::default()
        .acknowledge(RepairAcknowledge::Manual)
        .resend_wait(Duration::ZERO);
    let (r, _) = rig_clock("store-manual", false, repair);
    let (w, _) = recorded_loss(&r);
    assert_eq!(data_lost(&w)[0].state, Some(LossState::AwaitingOperator));
    assert_eq!(
        reader_states(&r, repair),
        vec![Some(LossState::AwaitingOperator)]
    );
    w.shutdown().unwrap();
}

/// Q-10377, from the manifest alone, so a restart and a reader read the same time.
#[test]
fn until_after_a_restart_counts_from_the_record_that_judged_the_copy_lost() {
    let repair = RepairConfig::default();
    let (r, clock) = rig_clock("store-until-judged", false, repair);
    let w = Writer::open(&r.config).unwrap();
    let id = w
        .define(&SeriesSpec::new("a/b/note", Kind::Text, ""))
        .unwrap();
    for t in 0..10 {
        emit(&w, id, t, "x");
    }
    // A record names no position above the synced mark.
    let w = reopen(&r, w);
    let now = clock.wall().0;
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let hour = 3_600_000_000_000;
    {
        let mut a = slot.wait().unwrap();
        for (body, at) in [
            (quarantined(&file(100)), now),
            (file_lost(&file(100)), now),
            (lost_in_bucket(&file(100)), now + 5 * hour),
        ] {
            a.append(body, at).unwrap();
        }
    }
    drop(slot);
    clock.advance(Duration::from_secs(6 * 3600));
    let w = reopen(&r, w);
    let want = Some(LossState::AwaitingResend {
        until: Timestamp(now + 29 * hour),
    });
    assert_eq!(data_lost(&w)[0].state, want);
    assert_eq!(reader_states(&r, repair), vec![want]);
    w.shutdown().unwrap();
}
