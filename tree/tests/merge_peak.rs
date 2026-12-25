//! Heap peak of a merge, counted by the allocator (design tree-memory section 10 step 7, premise P6): a week of
//! one-day parts of 38 five-second gauges merged into a week part, against a day's eight deltas merged into a day
//! part, both the way `merge_due` held them before the merge was streamed (every input decoded, the merged map, the
//! outputs); then the week merged by `merge_due` as it is now, read and written by block, which holds at most
//! `WORK_MEMORY` (M2). One test in this binary, so no other thread allocates while it counts.

mod files;

use files::*;
use std::sync::Arc;
use std::time::Duration;

use kvik_log::fs::StdFs;
use kvik_log::header::FileHeader;
use kvik_log::mark::ResetStamp;
use kvik_tree::part::{self, Class, Entry, Part, Run, write_part};
use kvik_tree::root::{self, Covered, PartRef, Root};
use kvik_tree::set::{self, Plan, Policy};
use kvik_tree::write::{Identity, Opening, TreeFiles, WORK_MEMORY};
use kvik_tree::{Kind, LEVELS, Params};

#[global_allocator]
static ALLOC: peak_alloc::PeakAlloc = peak_alloc::PeakAlloc;

const SERIES: u64 = 38;
const WEEK: i64 = 7 * DAY;
/// 2025-12-29T00:00Z, the Monday of `T0`'s week.
const W: i64 = T0 - (T0 - 4 * DAY).rem_euclid(WEEK);

fn run(series: u64, level: u8, from: i64, to: i64, n: u32, seq: u64) -> Run {
    let w = width(level);
    let first = from + (w - from.rem_euclid(w)) % w;
    Run {
        series,
        level,
        entries: (0..(to - first) / w)
            .map(|i| {
                let start = first + i * w;
                Entry {
                    start,
                    stale: false,
                    as_of: pos(3, seq * 100_000 + i as u64),
                    node: Some(node(Kind::Gauge, start, w, n, i as u32 ^ series as u32)),
                }
            })
            .collect(),
    }
}

/// A part over `[from, to)` of every series at every level whose spans fit in it.
fn part(file_id: u64, seq: u64, class: Class, period: (i64, i64), from: i64, to: i64) -> Part {
    let runs = (0..SERIES)
        .flat_map(|s| {
            [(1u8, 12u32), (2, 180), (3, 1_440), (4, 17_280)]
                .into_iter()
                .filter(move |&(l, _)| to - from >= width(l))
                .map(move |(l, n)| run(s, l, from, to, n, seq))
        })
        .collect();
    Part {
        header: part_header(file_id),
        seq,
        class,
        period_start: period.0,
        period_len: period.1 as u64,
        through: pos(3, seq * 100_000),
        levels: LEVELS.to_vec(),
        runs,
    }
}

fn root_of(parts: &[(Part, Vec<u8>)], from: i64, to: i64) -> Root {
    let refs: Vec<PartRef> = parts.iter().map(|(p, b)| set::part_ref(p, b)).collect();
    Root {
        header: FileHeader::new(root::KIND, 3, 50, to, STORE),
        seq: 50,
        checkpoint: pos(3, 9_000_000),
        lost: 0,
        reset: ResetStamp {
            sequence: 1,
            nonce: 1,
        },
        next_file_id: 100,
        floor: 0,
        levels: LEVELS.to_vec(),
        parts: refs,
        covered: LEVELS
            .iter()
            .map(|l| Covered {
                level: l.id,
                from,
                to,
            })
            .collect(),
        floors: Vec::new(),
        retired: Vec::new(),
    }
}

/// Peak heap above what is held before, of decoding every input, merging and writing the outputs.
fn whole_merge_peak(parts: &[(Part, Vec<u8>)], root: &Root, plan: &Plan) -> usize {
    let bytes: Vec<&[u8]> = parts.iter().map(|(_, b)| b.as_slice()).collect();
    let held = ALLOC.current_usage();
    ALLOC.reset_peak_usage();
    let decoded: Vec<Part> = bytes.iter().map(|b| Part::decode(b).unwrap()).collect();
    let template = FileHeader::new(part::KIND, 3, 0, T0, STORE);
    let p = Params::new(Kind::Gauge, None);
    let out = set::merge(root, &decoded, plan, &template, |_| Some(p)).unwrap();
    assert_eq!(out.len(), 1);
    for o in &out {
        write_part(o, std::io::sink()).unwrap();
    }
    drop(out);
    drop(decoded);
    ALLOC.peak_usage() - held
}

/// Peak heap of `merge_due` merging the week of `week` from files, and the merge's own high-water mark.
fn streamed_week_peak(week: &[(Part, Vec<u8>)]) -> (usize, usize) {
    let dir = std::env::temp_dir().join(format!("kvik-merge-peak-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let id = Identity {
        generation: 3,
        reset: ResetStamp {
            sequence: 1,
            nonce: 1,
        },
        store_id: STORE,
    };
    let opening = Opening {
        mark: pos(3, 9_000_000),
        fresh: false,
        wall: W + WEEK,
        now: Duration::ZERO,
        reset_after: None,
        lost: &kvik_tree::left_out::LeftOut::default(),
        released: false,
    };
    let (mut files, _) = TreeFiles::start(Arc::new(StdFs), &dir, id, opening, |_| false).unwrap();
    let parts: Vec<Part> = week
        .iter()
        .map(|(p, _)| {
            let mut p = p.clone();
            p.header.file_id = files.take_file_id();
            p
        })
        .collect();
    let written = files.write_parts(&parts).unwrap();
    drop(parts);
    let mut root = root_of(&[], W, W + WEEK);
    root.checkpoint = pos(3, 8_000_000);
    files
        .publish(root, written, W + WEEK, Duration::ZERO)
        .unwrap();

    let policy = Policy {
        late_window: DAY,
        minute_keep: 35 * DAY,
    };
    let at = W + 3 * WEEK + DAY;
    let p = Params::new(Kind::Gauge, None);
    let held = ALLOC.current_usage();
    ALLOC.reset_peak_usage();
    let mut m = files
        .begin_merge(at, &policy, at)
        .unwrap()
        .expect("the week is due");
    assert_eq!(m.plan().periods, vec![(W, WEEK as u64)]);
    let (mut units, mut longest) = (0, Duration::ZERO);
    loop {
        let t = std::time::Instant::now();
        let done = files.merge_unit(&mut m, |_| Some(p), 4_096).unwrap();
        longest = longest.max(t.elapsed());
        units += 1;
        if done {
            break;
        }
    }
    println!("week merge: {units} units of 4,096 winners, longest {longest:?}");
    let high = m.high_water();
    assert!(
        files
            .finish_merge(m, |_| Some(p), Duration::from_secs(60))
            .unwrap()
    );
    let peak = ALLOC.peak_usage() - held;
    assert_eq!(
        files.root().parts.len(),
        1,
        "the week part replaces the days"
    );
    drop(files);
    let _ = std::fs::remove_dir_all(&dir);
    (peak, high)
}

#[test]
fn a_week_merge_holds_its_blocks_and_runs_not_a_week_of_decoded_parts() {
    let week: Vec<(Part, Vec<u8>)> = (0..7)
        .map(|d| {
            let s = W + d * DAY;
            let p = part(
                d as u64 + 1,
                d as u64 + 1,
                Class::Merged,
                (s, DAY),
                s,
                s + DAY,
            );
            let b = p.encode().unwrap();
            (p, b)
        })
        .collect();
    let file: usize = week.iter().map(|(_, b)| b.len()).sum();
    let root = root_of(&week, W, W + WEEK);
    let plan = Plan {
        inputs: (1..=7).collect(),
        periods: vec![(W, WEEK as u64)],
        rollups: true,
        minute_from: W - 35 * DAY,
    };
    let week_peak = whole_merge_peak(&week, &root, &plan);
    let (stream_peak, high) = streamed_week_peak(&week);
    drop(week);

    let slice = 3 * 60 * kvik_tree::MINUTE;
    let day: Vec<(Part, Vec<u8>)> = (0..8)
        .map(|i| {
            let s = W + i * slice;
            let p = part(
                i as u64 + 1,
                i as u64 + 1,
                Class::Delta,
                (W, DAY),
                s,
                s + slice,
            );
            let b = p.encode().unwrap();
            (p, b)
        })
        .collect();
    let root = root_of(&day, W, W + DAY);
    let plan = Plan {
        inputs: (1..=8).collect(),
        periods: vec![(W, DAY as u64)],
        rollups: true,
        minute_from: W - 35 * DAY,
    };
    let day_peak = whole_merge_peak(&day, &root, &plan);

    let mib = |b: usize| b as f64 / f64::from(1 << 20);
    println!(
        "week inputs {:.1} MiB, whole week merge peak {:.1} MiB, whole day merge peak {:.1} MiB, ratio {:.2}; \
         streamed week merge peak {:.1} MiB, its high-water mark {:.1} MiB",
        mib(file),
        mib(week_peak),
        mib(day_peak),
        week_peak as f64 / day_peak as f64,
        mib(stream_peak),
        mib(high),
    );
    assert!(stream_peak <= WORK_MEMORY, "streamed peak {stream_peak}");
    assert!(high <= WORK_MEMORY, "high-water mark {high}");
    assert!(
        stream_peak * 10 < week_peak,
        "streamed {stream_peak} against whole {week_peak}"
    );
}
