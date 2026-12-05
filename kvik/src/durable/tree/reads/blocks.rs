//! A reader's tree blocks: the cache never holds more than its share (the reader bound), whatever charts and roots come,
//! and a block that fails its checks sends its part's period to facts (design tree-memory sections 5 and 7).

use proptest::prelude::*;

use kvik_log::fs::{Fs, OpenMode};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use kvik_tree::part::write_part;
use kvik_tree::read::{open_part, read_part};
use kvik_tree::root::{Covered, PartRef};
use kvik_tree::write::{DIR, part_name};

use super::{HOUR, MIN, Rig, assert_charts, assert_t7_on, history, resolutions, spaced};
use crate::durable::buckets_of;
use crate::durable::tree::read::{Miss, TreeAt};
use crate::durable::windows::nodes::NODES_USED;
use crate::read::Resolution;
use crate::time::{TimeRange, Timestamp};
use crate::types::SeriesId;

#[derive(Clone, Copy, Debug)]
enum Block {
    Nodes,
    Directory,
}

/// Flips a byte in the body of a block of the newest root's part `k`: the first nodes block of its least series'
/// 15-minute level, or its first directory block; returns that part's record.
fn damage_block(rig: &Rig, k: usize, block: Block) -> PartRef {
    let root = rig.newest_root();
    let r = root.parts[k % root.parts.len()];
    let f = open_part(&rig.fs, &rig.dir, &root, r.file_id).unwrap();
    let records = |s, level| f.blocks(s, level, i64::MIN, i64::MAX).unwrap();
    let offset = match block {
        Block::Nodes => records(r.least_series, 2)[0].offset,
        // Directory blocks follow the last nodes block.
        Block::Directory => f
            .runs()
            .unwrap()
            .into_iter()
            .flat_map(|(s, level)| records(s, level))
            .map(|d| d.offset + u64::from(d.len))
            .max()
            .unwrap(),
    };
    let path = rig
        .dir
        .join(DIR)
        .join(part_name(root.header.generation, r.file_id));
    let file = rig.fs.open(&path, OpenMode::ReadWrite).unwrap();
    let at = offset + 24;
    let mut b = [0u8];
    file.read_at(&mut b, at).unwrap();
    file.write_at(&[b[0] ^ 0x5a], at).unwrap();
    let f = open_part(&rig.fs, &rig.dir, &root, r.file_id).unwrap();
    let read = f
        .blocks(r.least_series, 2, i64::MIN, i64::MAX)
        .and_then(|d| f.read(&d[0]));
    assert!(read.is_err(), "{block:?} block at {offset} still reads");
    r
}

fn first_day() -> Vec<(i64, u8)> {
    (0..1_500i64)
        .map(|k| (k * 97 * super::S, (k % 251) as u8))
        .collect()
}

/// The first chart after the damage is of the damaged block's series alone: the part's period takes facts and the
/// other parts still serve it (design tree-memory section 7).
fn assert_a_damaged_block_sends_only_its_parts_period_to_facts(name: &str, block: Block) {
    let mut rig = Rig::new_hand(name);
    history(&mut rig, &first_day(), &[], true);
    let damaged = damage_block(&rig, 0, block);
    let reader = rig.reader();
    reader.set_tree_blocks(1 << 20);
    let now = rig.now();
    let &(id, shape) = rig
        .ids
        .iter()
        .find(|(id, _)| u64::from(id.0) == damaged.least_series)
        .unwrap();
    let (a, b) = (now - 50 * HOUR, now);
    let range = TimeRange::new(Timestamp(a), Timestamp(b));
    let quarter = Resolution::Step(Duration::from_secs(900));
    let before = NODES_USED.with(std::cell::Cell::get);
    let got = buckets_of(&reader, &[id], range, quarter).unwrap();
    let used = NODES_USED.with(std::cell::Cell::get) - before;
    assert!(used > 0, "the other parts serve the damaged series");
    reader.no_tree.store(true, Ordering::Relaxed);
    let want = buckets_of(&reader, &[id], range, quarter).unwrap();
    reader.no_tree.store(false, Ordering::Relaxed);
    assert_charts(&got[0], &want[0], shape, (a, b), quarter);
    assert_t7_on(&reader, &rig, &super::ranges(now));
    let c = reader.tree_counts();
    assert_eq!(c.damaged, 1, "{c:?}");
    let root = rig.newest_root();
    assert!(root.parts.len() >= 2 && root.parts.contains(&damaged));
}

#[test]
fn a_nodes_block_that_fails_its_checks_sends_only_its_parts_period_to_facts() {
    assert_a_damaged_block_sends_only_its_parts_period_to_facts("damaged-nodes", Block::Nodes);
}

#[test]
fn a_directory_block_that_fails_its_checks_sends_only_its_parts_period_to_facts() {
    assert_a_damaged_block_sends_only_its_parts_period_to_facts(
        "damaged-directory",
        Block::Directory,
    );
}

/// Q-2441: two live parts of one `seq` holding one key, which no root on disk may list (T.12), serve nothing there.
#[test]
fn a_part_listed_twice_under_one_seq_serves_no_tied_key_and_its_charts_take_facts() {
    let mut rig = Rig::new("tie");
    history(&mut rig, &first_day(), &[], true);
    let mut root = rig.newest_root();
    let fs: Arc<dyn Fs> = Arc::new(rig.fs.clone());
    for r in root.parts.clone() {
        let mut p = read_part(&*fs, &rig.dir, &root, r.file_id).unwrap();
        p.header.file_id = root.next_file_id;
        root.next_file_id += 1;
        let (twin, bytes) = write_part(&p, Vec::new()).unwrap();
        assert_eq!(twin.seq, r.seq);
        rig.write(&part_name(root.header.generation, twin.file_id), &bytes);
        root.parts.push(twin);
    }
    let tree = TreeAt::of_root(root.clone(), fs, &rig.dir, 1 << 20);
    let w = tree.window(i64::MIN, i64::MAX);
    for &(id, _) in &rig.ids {
        let got = tree.each_visible(&w, id.0, 2, (i64::MIN, i64::MAX), |_| true);
        assert_eq!(got, Err(Miss::Unserved), "series {}", id.0);
    }
    let reader = rig.reader();
    reader.pin_tree_root(root);
    let now = rig.now();
    let used = assert_t7_on(&reader, &rig, &[(now - 50 * HOUR, now)]);
    assert_eq!(used, 0, "nodes used");
    assert!(reader.tree_counts().served > 0);
}

#[test]
fn lookups_by_block_give_exactly_the_visible_entries_under_a_floor_and_a_narrowed_cover() {
    let mut rig = Rig::new("visible");
    history(&mut rig, &first_day(), &[], true);
    rig.advance(30 * HOUR);
    rig.emit(
        crate::types::Intent::Normal,
        &[(MIN, 4), (2 * HOUR, 5), (26 * HOUR, 6)],
    );
    rig.checkpoint();
    let now = rig.now();
    let mut seqs: Vec<u64> = rig.newest_root().parts.iter().map(|p| p.seq).collect();
    seqs.sort_unstable();
    let highest = *seqs.last().unwrap();
    assert!(
        seqs[0] < highest,
        "a floor at the highest seq hides a part: {seqs:?}"
    );
    let q = 15 * MIN;
    let at = |t: i64| t - t.rem_euclid(q);
    let fs: Arc<dyn kvik_log::fs::Fs> = Arc::new(rig.fs.clone());
    let mut seen = [0usize; 2];
    for (k, floor) in [0, highest].into_iter().enumerate() {
        let mut root = rig.newest_root();
        root.floor = floor;
        root.covered.retain(|c| c.level != 2);
        root.covered.push(Covered {
            level: 2,
            from: at(now - 40 * HOUR),
            to: at(now - 3 * HOUR),
        });
        let parts: Vec<_> = root
            .parts
            .iter()
            .map(|p| read_part(&*fs, &rig.dir, &root, p.file_id).unwrap())
            .collect();
        let tree = TreeAt::of_root(root.clone(), fs.clone(), &rig.dir, 4_000);
        let w = tree.window(i64::MIN, i64::MAX);
        let want = kvik_tree::set::visible(&w.root, &parts).unwrap();
        for &(id, _) in &rig.ids {
            for level in w.root.levels.iter().map(|l| l.id) {
                for from in [i64::MIN, at(now - 30 * HOUR) + 5 * MIN] {
                    let mut got = Vec::new();
                    tree.each_visible(&w, id.0, level, (from, i64::MAX), |e| {
                        got.push(e.clone());
                        true
                    })
                    .unwrap();
                    let s = u64::from(id.0);
                    let expect: Vec<_> = want
                        .range((s, level, from)..=(s, level, i64::MAX))
                        .map(|(k, v)| (k.2, v.stale, v.node.clone()))
                        .collect();
                    let got: Vec<_> = got
                        .into_iter()
                        .map(|e| (e.start, e.stale, e.node))
                        .collect();
                    assert_eq!(
                        got, expect,
                        "floor {floor} series {} level {level} from {from}",
                        id.0
                    );
                    seen[k] += got.len();
                }
            }
        }
    }
    assert!(
        seen[0] > 100 && seen[1] > 0 && seen[1] < seen[0],
        "{seen:?} entries compared"
    );
}

#[test]
fn a_cache_smaller_than_the_blocks_a_chart_reads_evicts_and_stays_within_its_cap() {
    let mut rig = Rig::new("evicting");
    history(&mut rig, &first_day(), &[], true);
    let reader = rig.reader();
    let cap = 6_000;
    reader.set_tree_blocks(cap);
    let used = assert_t7_on(&reader, &rig, &super::ranges(rig.now()));
    let c = reader.tree_counts();
    assert!(used > 100, "covered spans served: {used}");
    assert!(c.blocks_most > cap / 2 && c.blocks_most <= cap, "{c:?}");
    assert!(reader.tree_blocks_held() <= cap);
}

#[test]
fn a_cache_of_no_weight_keeps_no_block_and_charts_equal_the_fact_path() {
    let mut rig = Rig::new("no-cache");
    history(&mut rig, &first_day(), &[], true);
    let reader = rig.reader();
    reader.set_tree_blocks(0);
    let used = assert_t7_on(&reader, &rig, &super::ranges(rig.now()));
    assert!(used > 100, "covered spans served: {used}");
    assert_eq!(reader.tree_counts().blocks_most, 0);
}

#[derive(Clone, Debug)]
enum Op {
    /// A chart of every series: range index, resolution index.
    Chart(usize, usize),
    /// A later root covering only a stretch of the 15-minute level: hours back, length in hours.
    Narrow(i64, i64),
    /// More readings, so that the stretch above K grows.
    Emit(u8),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => (0usize..6, 0usize..9).prop_map(|(r, s)| Op::Chart(r, s)),
        1 => (1i64..40, 1i64..20).prop_map(|(f, l)| Op::Narrow(f, l)),
        1 => any::<u8>().prop_map(Op::Emit),
    ]
}

/// The reader bound: after every chart of any sequence of charts, roots and readings, the block cache holds at most its cap,
/// and each chart equals the fact path's (T7); part `part` of [`super::generated::PARTS`].
fn the_block_cache_never_passes_its_cap_and_charts_equal_the_fact_path(part: u32) {
    use proptest::test_runner::{RngSeed, TestRunner};
    let config = ProptestConfig::default();
    let rng_seed = match config.rng_seed {
        RngSeed::Fixed(s) => RngSeed::Fixed(s.wrapping_add(u64::from(part))),
        random => random,
    };
    // Q-2131: 24 cases unless `PROPTEST_CASES` says otherwise, at most 1,024 a run (Q-2113) over all parts; Q-2132,
    // Q-3061.
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(24u32)
        .min(1024);
    let mut runner = TestRunner::new(ProptestConfig {
        cases: (cases / super::generated::PARTS).max(1),
        max_shrink_iters: 64,
        rng_seed,
        ..config
    });
    let inputs = (
        prop::collection::vec((any::<u16>(), any::<u8>()), 1..300),
        0usize..40_000,
        prop::collection::vec(op(), 1..12),
    );
    runner
        .run(&inputs, |(gaps, cap, ops)| {
            let mut rig = Rig::new_hand("m1");
            history(&mut rig, &spaced(&gaps), &[], true);
            let reader = rig.reader();
            reader.set_tree_blocks(cap);
            let ids: Vec<SeriesId> = rig.ids.iter().map(|(id, _)| *id).collect();
            for op in ops {
                let now = rig.now();
                match op {
                    Op::Chart(k, res) => {
                        let (a, b) = super::ranges(now)[k];
                        let res = resolutions()[res];
                        let range = TimeRange::new(Timestamp(a), Timestamp(b));
                        reader.no_tree.store(true, Ordering::Relaxed);
                        let want = buckets_of(&reader, &ids, range, res);
                        reader.no_tree.store(false, Ordering::Relaxed);
                        let got = buckets_of(&reader, &ids, range, res);
                        match (&got, &want) {
                            (Ok(g), Ok(w)) => {
                                for ((g, w), (_, shape)) in g.iter().zip(w).zip(&rig.ids) {
                                    assert_charts(g, w, *shape, (a, b), res);
                                }
                            }
                            _ => prop_assert_eq!(format!("{got:?}"), format!("{want:?}")),
                        }
                    }
                    Op::Narrow(from, len) => {
                        let q = 15 * MIN;
                        let at = |t: i64| t - t.rem_euclid(q);
                        rig.narrow(vec![Covered {
                            level: 2,
                            from: at(now - from * HOUR),
                            to: at(now - from * HOUR) + len * HOUR,
                        }]);
                    }
                    Op::Emit(c) => {
                        rig.advance(3 * MIN);
                        rig.emit(
                            crate::types::Intent::Normal,
                            &[(MIN, c), (20 * super::S, c ^ 3)],
                        );
                    }
                }
                let c = reader.tree_counts();
                prop_assert!(c.blocks_most <= cap, "{:?}", c);
                prop_assert!(reader.tree_blocks_held() <= cap);
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn the_block_cache_never_passes_its_cap_and_charts_equal_the_fact_path_part_1() {
    the_block_cache_never_passes_its_cap_and_charts_equal_the_fact_path(1);
}

#[test]
fn the_block_cache_never_passes_its_cap_and_charts_equal_the_fact_path_part_2() {
    the_block_cache_never_passes_its_cap_and_charts_equal_the_fact_path(2);
}

#[test]
fn the_block_cache_never_passes_its_cap_and_charts_equal_the_fact_path_part_3() {
    the_block_cache_never_passes_its_cap_and_charts_equal_the_fact_path(3);
}

#[test]
fn the_block_cache_never_passes_its_cap_and_charts_equal_the_fact_path_part_4() {
    the_block_cache_never_passes_its_cap_and_charts_equal_the_fact_path(4);
}
