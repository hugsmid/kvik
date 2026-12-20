//! Roadmap 6.4b: facts read back from compacted files equal the Parquet export's rows for
//! generated histories of every series kind with late and corrected facts, across compaction and a restart.

mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::history::{self, Gen, History, SHAPES};
use common::{at, bits, block_on, read_back};
use kvik::{Fact, Reader, SeriesId, SettleError, Store, View};
use kvik_export::{ExportOptions, ExportRow, Flags, export_series};
use proptest::prelude::*;

const VIEWS: [View; 2] = [View::Current, View::History];

type Snapshot = BTreeMap<(u32, u8), Vec<ExportRow>>;

fn facts(r: &Reader, id: SeriesId, view: View) -> Vec<ExportRow> {
    r.facts(id, at(-1_000_000)..at(1_000_000), view)
        .unwrap()
        .map(|f| row(&f.unwrap()))
        .collect()
}

/// Built field by field rather than through `ExportRow::from`, so a fault in that conversion cannot hide.
fn row(f: &Fact) -> ExportRow {
    ExportRow {
        series: f.series,
        t: f.t,
        position: f.position,
        received_at: f.received_at,
        value: f.value.clone(),
        quality: f.quality,
        supplied_quality: f.supplied_quality,
        flags: Flags {
            future: f.flags.future,
            late: f.flags.late,
            revise: f.flags.revise,
            host_time: f.flags.host_time,
            unsynced_clock: f.flags.unsynced_clock,
            no_value: f.flags.no_value,
            rounded: f.flags.rounded,
        },
        changed_at: f.changed_at,
    }
}

fn exported(r: &Reader, id: SeriesId, view: View) -> Vec<ExportRow> {
    let mut out = Vec::new();
    export_series(r, id, &ExportOptions::default().view(view), &mut out).unwrap();
    read_back(&out)
}

fn snapshot(r: &Reader, ids: &[SeriesId]) -> Snapshot {
    let mut s = Snapshot::new();
    for &id in ids {
        for (i, view) in VIEWS.into_iter().enumerate() {
            s.insert((id.0, i as u8), facts(r, id, view));
        }
    }
    s
}

fn assert_export_matches(r: &Reader, ids: &[SeriesId], expected: &Snapshot, stage: &str) {
    for &id in ids {
        for (i, view) in VIEWS.into_iter().enumerate() {
            let want = &expected[&(id.0, i as u8)];
            assert_eq!(
                bits(&facts(r, id, view)),
                bits(want),
                "{stage}: facts of {id:?} {view:?}"
            );
            assert_eq!(
                bits(&exported(r, id, view)),
                bits(want),
                "{stage}: export of {id:?} {view:?}"
            );
        }
    }
}

fn emit(store: &Store, ids: &[SeriesId], clock: &kvik::env::ManualClock, batch: &[Gen]) {
    let readings: Vec<_> = batch.iter().map(|g| history::reading(ids, g)).collect();
    block_on(store.emit(&readings)).unwrap();
    clock.advance(Duration::from_secs(2));
}

fn stored(s: &Snapshot) -> u64 {
    s.iter()
        .filter(|((_, v), _)| *v == 1)
        .map(|(_, rows)| rows.len() as u64)
        .sum()
}

/// Seals and compacts until the chunk files of this process hold `rows` facts.
fn compact(store: &Store, clock: &kvik::env::ManualClock, rows: u64) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        clock.advance(Duration::from_secs(2));
        settled(|| store.settle(), deadline);
        let m = store.stats().maintenance;
        assert_eq!(m.failed_runs, 0, "{m:?}");
        if m.rows_compacted >= rows {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{rows} facts not compacted: {m:?}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Calls `settle` until it succeeds; `SettleError::Failed` (a release landing during the tree's pass) is for the
/// caller to call again (its rustdoc).
fn settled(mut settle: impl FnMut() -> Result<(), SettleError>, deadline: std::time::Instant) {
    loop {
        match settle() {
            Ok(()) => return,
            Err(SettleError::Failed { cause }) if std::time::Instant::now() < deadline => {
                eprintln!("settle failed, calling again: {cause}");
            }
            Err(e) => panic!("settle: {e:?}"),
        }
    }
}

#[test]
fn settled_calls_again_after_a_failed_settle() {
    let mut fails = 2;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    settled(
        || {
            if fails == 0 {
                return Ok(());
            }
            fails -= 1;
            Err(SettleError::Failed {
                cause: "the read's cut expired; start it again".into(),
            })
        },
        deadline,
    );
    assert_eq!(fails, 0);
}

/// Runs a history: early batches, compaction, late batches, compaction, a restart; the export matches the facts
/// read before any compaction (extended by the late batches) at every stage.
fn run(h: &History) {
    let (env, clock) = history::env();
    let store = history::open(&env, true);
    let ids: Vec<_> = SHAPES
        .iter()
        .map(|&s| block_on(store.define_series(history::spec(s))).unwrap())
        .collect();
    clock.advance(Duration::from_secs(3_600));
    for b in &h.early {
        emit(&store, &ids, &clock, b);
    }
    let before = snapshot(&store.reader(), &ids);
    let early = stored(&before);
    compact(&store, &clock, early);
    assert_export_matches(&store.reader(), &ids, &before, "after the first compaction");

    for b in &h.late {
        emit(&store, &ids, &clock, b);
    }
    let before = snapshot(&store.reader(), &ids);
    compact(&store, &clock, stored(&before));
    assert_export_matches(
        &store.reader(),
        &ids,
        &before,
        "after the second compaction",
    );

    block_on(store.shutdown()).unwrap();
    drop(store);
    let store = history::open(&env, false);
    assert_export_matches(&store.reader(), &ids, &before, "after a restart");
    for b in &h.early {
        let fresh: Vec<_> = b
            .iter()
            .map(|g| Gen {
                slot: g.slot + 24,
                ..g.clone()
            })
            .collect();
        emit(&store, &ids, &clock, &fresh);
    }
    let again = snapshot(&store.reader(), &ids);
    let new = stored(&again) - stored(&before);
    assert!(new > 0, "the restart stage stored no new facts");
    compact(&store, &clock, new);
    assert_export_matches(&store.reader(), &ids, &again, "after compaction on restart");
    block_on(store.shutdown()).unwrap();
}

proptest! {
    #[test]
    fn compacted_facts_equal_the_exported_rows_across_late_data_and_a_restart(h in history::history()) {
        run(&h);
    }
}

#[test]
fn a_correction_and_a_late_fact_landing_on_compacted_data_match_the_export() {
    let g = |shape, slot, value| Gen {
        shape,
        slot,
        value,
        quality: 0,
        version: 1,
    };
    let early = (0..SHAPES.len())
        .flat_map(|s| [g(s, 5, 1), g(s, 6, 2)])
        .collect();
    let late = (0..SHAPES.len())
        .flat_map(|s| {
            [
                g(s, 5, 9),
                g(s, 1, 3),
                g(s, 2, -1),
                Gen {
                    version: 4,
                    ..g(s, 6, -3)
                },
            ]
        })
        .collect();
    run(&History {
        early: vec![early],
        late: vec![late],
    });
}
