//! The cost report of step 3 (chunk track design §6.2 C3f2): store size a day over 30 days with the release on and
//! the hour and day merges on, small and bulk shapes, on a stepped clock. Run by hand:
//! `cargo test --release -p kvik --lib release_cost -- --ignored --nocapture`.

use std::time::Duration;

use super::super::chunk_rig::ChunkRig;
use crate::durable::release_executor::{Did, Inputs, Releaser};
use crate::env::Monotonic;
use kvik_files::release::Rules;
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::lease::LeaseTable;

const MIN: i64 = 60_000_000_000;

fn bytes_under(rig: &ChunkRig, sub: &str) -> u64 {
    let root = rig.dir.join(sub);
    rig.fs
        .paths()
        .into_iter()
        .filter(|p| p.starts_with(&root))
        .filter_map(|p| rig.fs.open(&p, OpenMode::Read).and_then(|f| f.len()).ok())
        .sum()
}

/// `day`: the process has run this many days on the stepped monotonic clock, so stale leases expire.
pub(super) fn release(rig: &ChunkRig, rel: &mut Releaser, leases: &mut LeaseTable, day: i64) {
    let slot = rig
        .w
        .manifest
        .as_ref()
        .and_then(|m| m.slot.clone())
        .unwrap();
    let mut d = slot.wait().unwrap();
    let damaged = kvik_files::damage::Damaged::default();
    let x = Inputs {
        fs: &rig.fs,
        dir: &rig.dir,
        store_id: rig.w.store_id,
        now: rig.clock.wall().0,
        synchronised: true,
        monotonic: Monotonic(u64::try_from(day + 1).unwrap() * 86_400_000_000_000),
        damaged: &damaged,
        backup: None,
        budget: 1 << 20,
    };
    for _ in 0..1_000_000 {
        match rel.step(&mut *d, &x, leases).unwrap() {
            Did::Nothing | Did::Held(_) => return,
            _ => {}
        }
    }
}

fn shape(name: &str, series: usize) {
    let mut rig = ChunkRig::new(&format!("release-cost-{name}"), series);
    let rules = Rules {
        release_after: Some(Duration::from_secs(7 * 24 * 3_600)),
        grace: Duration::from_secs(3_600),
    };
    let boot = rig.config.env.boot.current().unwrap_or_default();
    let mut rel = Releaser::new(Monotonic(0), rules);
    let mut leases = LeaseTable::new(boot);
    let days: i64 = std::env::var("KVIK_RELEASE_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);
    for day in 0..days {
        for hour in day * 24..(day + 1) * 24 {
            for m in 0..60 {
                let t = (hour * 60 + m) * MIN;
                let rows: Vec<_> = (0..series).map(|s| (s, t, (t / MIN % 97) as f64)).collect();
                if m == 0 && hour > 0 {
                    rig.seal_then(&rows);
                } else {
                    rig.emit(&rows);
                }
            }
            if hour % 2 == 1 {
                rig.compact();
            }
        }
        rig.merge(kvik_chunk::file::Level::Hour);
        rig.merge(kvik_chunk::file::Level::Day);
        release(&rig, &mut rel, &mut leases, day);
        let s = rel.stats();
        println!(
            "| {name} | {} | {} | {} | {} | {} | {} | {:?} |",
            day + 1,
            bytes_under(&rig, "log") >> 10,
            bytes_under(&rig, "data") >> 10,
            bytes_under(&rig, "") >> 10,
            s.released_segments,
            s.awaiting_bytes >> 10,
            s.awaiting_why,
        );
    }
}

#[test]
#[ignore = "a measurement, run by hand"]
fn release_cost_report_store_size_a_day() {
    println!(
        "| shape | day | log KiB | data KiB | store KiB | segments released | awaiting KiB | why |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    shape("small", 38);
    shape("bulk", 400);
}
