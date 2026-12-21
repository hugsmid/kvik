//! A clean shutdown after a crash recovery leaves the next start seeded (A.18 Validation, `spec.md` §3 Order of a
//! start): no slower than the start after the crash.

use super::super::{PROBE, Probe};
use super::world::*;
use crate::durable::torn_tail_tests::{KILLS, killed_in_log_write};
use crate::health::LossCause;
use crate::time::Timestamp;
use crate::types::{Reading, SeriesId, Value};

fn reopened_seeded(w: &mut World) -> Result<(), Option<&'static str>> {
    PROBE.set(Probe::default());
    w.reopen();
    if w.store().stats().ingest.start_seeded {
        Ok(())
    } else {
        Err(PROBE.get().rejected)
    }
}

/// The recorded losses of a truncated tail.
fn truncated_tails(w: &World) -> usize {
    let losses = w.store().losses();
    losses
        .iter()
        .filter(|l| l.recorded && l.cause == LossCause::TruncatedTail)
        .count()
}

fn log_bytes(w: &World) -> usize {
    w.fs.paths()
        .iter()
        .filter(|p| p.starts_with(w.dir.join("log")))
        .filter_map(|p| w.fs.read(p))
        .map(|b| b.len())
        .sum()
}

#[test]
fn a_clean_shutdown_after_a_torn_tail_recovery_leaves_the_next_start_seeded() {
    let n = kvik_log::directory::cadence::SHUTDOWN_POSITIONS as i64 + 10;
    for (whole, fifths) in KILLS {
        let at = format!("torn at {fifths}/5 of a batch after {whole}");
        let mut w = World::new();
        let readings: Vec<Reading> = (0..n)
            .map(|k| Reading::new(SeriesId(1), Timestamp(T0 - n * S + k * S), Value::F64(1.0)))
            .collect();
        for chunk in readings.chunks(20_000) {
            block_on(w.store().emit(chunk)).unwrap();
        }
        w.shut();
        assert_eq!(reopened_seeded(&mut w), Ok(()), "{at}: clean");
        let before = truncated_tails(&w);
        let emit = |j: usize| {
            let r = Reading::new(SeriesId(1), Timestamp(T0 + j as i64 * S), Value::F64(2.0));
            block_on(w.store().emit(&[r])).unwrap();
        };
        (0..whole).for_each(emit);
        let killed = killed_in_log_write(&w.fs, &w.dir, fifths, || emit(whole));
        w.kill();
        w.fs = killed;
        assert_eq!(reopened_seeded(&mut w), Ok(()), "{at}: after the kill");
        assert_eq!(
            truncated_tails(&w),
            before + 1,
            "{at}: the kill tore the tail"
        );
        w.shut();
        let bytes = log_bytes(&w);
        assert_eq!(
            reopened_seeded(&mut w),
            Ok(()),
            "{at}: clean after the recovery, whole log of {bytes} bytes read"
        );
    }
}
