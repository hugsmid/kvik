//! What the start of a released store keeps of a fact acknowledged above the synced mark (`spec.md` §3 Recovery rules 1
//! and 3).

use super::executor::everything;
use super::*;

/// Rule 3 keeps every complete batch after a reboot. After a remount within the boot, rule 1 cuts the log at the
/// synced mark: its accepted limit is the last batch acknowledged.
#[test]
fn the_last_fact_of_a_released_store_outlives_a_reboot_and_only_a_remount_within_the_boot_takes_it()
{
    let id = SeriesId(1);
    for reboot in [true, false] {
        let mut r = released_store(&format!("last-fact-{reboot}"));
        let before = everything(&r, id);
        let w = Writer::open(&r.config).unwrap();
        // The log's timers follow the test's clock, which stands still: nothing syncs the mark after this batch.
        emit(&w, id, 2_000, "LAST");
        assert!({
            let log = w.log().as_ref().unwrap().stats();
            log.mark_synced < log.durable
        });
        r.fs.crash_after(0);
        drop(w);
        r.fs.restart();
        let held = everything(&r, id);
        assert_eq!(held.len(), before.len() + 1);
        if reboot {
            r.power_loss();
        } else {
            r.fs.power_loss();
        }
        let w = Writer::open(&r.config).unwrap();
        w.shutdown().unwrap();
        drop(w);
        let want = if reboot { &held } else { &before };
        assert_eq!(&everything(&r, id), want, "reboot {reboot}");
    }
}
