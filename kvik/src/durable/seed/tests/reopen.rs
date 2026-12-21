//! A clean shutdown after a crash recovery leaves the next start seeded (A.18 Validation, `spec.md` §3 Order of a
//! start): no slower than the start after the crash.

use super::super::{PROBE, Probe};
use super::world::*;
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
    for torn_after in [1usize, 8, 13, 21] {
        let mut w = World::new();
        let readings: Vec<Reading> = (0..n)
            .map(|k| Reading::new(SeriesId(1), Timestamp(T0 - n * S + k * S), Value::F64(1.0)))
            .collect();
        for chunk in readings.chunks(20_000) {
            block_on(w.store().emit(chunk)).unwrap();
        }
        w.shut();
        assert_eq!(reopened_seeded(&mut w), Ok(()), "{torn_after}: clean");
        w.fs.crash_after(torn_after);
        for j in 0..40 {
            let r = Reading::new(SeriesId(1), Timestamp(T0 + j * S), Value::F64(2.0));
            let _ = block_on(w.store().emit(&[r]));
        }
        w.kill();
        assert_eq!(
            reopened_seeded(&mut w),
            Ok(()),
            "{torn_after}: after the kill"
        );
        w.shut();
        let bytes = log_bytes(&w);
        assert_eq!(
            reopened_seeded(&mut w),
            Ok(()),
            "{torn_after}: clean after the recovery, whole log of {bytes} bytes read"
        );
    }
}
