//! RC-5: every position a view reads comes from exactly one source, across publish, merge and removal interleaved
//! with the rounds of a reader that follows (design reader-cuts 5, 8).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use kvik_chunk::file::Level;
use kvik_log::fs::Fs;
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use super::super::chunk_rig::ChunkRig;
use crate::durable::reader::DurableReader;
use crate::durable::reader::facts::facts_of;
use crate::read::View as ReadView;
use crate::time::{TimeRange, Timestamp};
use crate::types::Fact;

const H: i64 = 3_600_000_000_000;

#[derive(Clone, Debug)]
enum Event {
    Emit(Vec<(usize, i64, i8)>),
    SealThenEmit(Vec<(usize, i64, i8)>),
    Publish,
    Merge,
    /// Unlinks every compacted file the newest catalogue no longer holds.
    Remove,
}

fn rows() -> impl Strategy<Value = Vec<(usize, i64, i8)>> {
    prop::collection::vec((0usize..3, 0i64..40, any::<i8>()), 1..4)
}

fn events() -> impl Strategy<Value = Vec<Event>> {
    prop::collection::vec(
        prop_oneof![
            3 => rows().prop_map(Event::Emit),
            2 => rows().prop_map(Event::SealThenEmit),
            2 => Just(Event::Publish),
            1 => Just(Event::Merge),
            1 => Just(Event::Remove),
        ],
        1..12,
    )
}

fn read(r: &Arc<DurableReader>, rig: &ChunkRig, view: ReadView) -> String {
    let all = TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX));
    format!(
        "{:?}",
        facts_of(r.clone(), &rig.ids, all, view).and_then(|s| s.collect::<Result<Vec<Fact>, _>>())
    )
}

fn scaled(rows: &[(usize, i64, i8)]) -> Vec<(usize, i64, f64)> {
    rows.iter()
        .map(|&(s, t, v)| (s, t * H / 8, f64::from(v)))
        .collect()
}

fn remove_retired(rig: &ChunkRig) {
    let v = Arc::new(rig.reader()).snapshot().unwrap();
    let live: std::collections::BTreeSet<_> = v
        .chunks()
        .files()
        .iter()
        .map(|f| (f.generation, f.file_id))
        .collect();
    for (key, path) in rig.files() {
        if !live.contains(&key) {
            rig.fs.remove_file(&path).unwrap();
        }
    }
}

fn run(rig: &mut ChunkRig, events: &[Event]) -> Result<(), TestCaseError> {
    let follower = Arc::new(rig.reader());
    for e in events {
        match e {
            Event::Emit(r) => rig.emit(&scaled(r)),
            Event::SealThenEmit(r) => rig.seal_then(&scaled(r)),
            Event::Publish => {
                rig.compact();
            }
            Event::Merge => {
                rig.merge(Level::Hour);
            }
            Event::Remove => remove_retired(rig),
        }
        let fresh = Arc::new(rig.reader());
        let oracle = Arc::new(rig.reader());
        oracle.log_only.store(true, Ordering::Relaxed);
        for view in [ReadView::Current, ReadView::History] {
            let want = read(&oracle, rig, view);
            prop_assert_eq!(
                &read(&follower, rig, view),
                &want,
                "follower {:?} after {:?}",
                view,
                e
            );
            prop_assert_eq!(
                &read(&fresh, rig, view),
                &want,
                "fresh {:?} after {:?}",
                view,
                e
            );
        }
    }
    prop_assert!(
        follower.damage_reasons().is_empty(),
        "{:?}",
        follower.damage_reasons()
    );
    Ok(())
}

#[test]
fn every_view_accounts_for_every_position_across_publish_merge_and_removal() {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(32u32)
        .min(1024);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        max_shrink_iters: 64,
        ..ProptestConfig::default()
    });
    let n = std::sync::atomic::AtomicU64::new(0);
    runner
        .run(&events(), |events| {
            let k = n.fetch_add(1, Ordering::Relaxed);
            let mut rig = ChunkRig::new(&format!("accounting-{k}"), 3);
            run(&mut rig, &events)
        })
        .unwrap();
}
