//! C4d1 (chunks design 7.4): the heap a week merge allocates on the worst shapes, counted by the allocator. The
//! merge reads its inputs whole, so the bound is a ceiling on today's code, not `maintenance.memory` (Q-7672).

use std::collections::{BTreeMap, BTreeSet};

use kvik_chunk::file::Level;
use kvik_log::setaside::SetAside;

use super::super::final_path;
use super::super::merge::{MergeInput, merge};
use super::super::run::{RunInput, run};
use super::task::{heavy_shapes, put_all};
use super::{DAY, input, temp_dir};

const ALLOC_CHILD: &str = "KVIK_MERGE_ALLOC_CHILD";

/// Runs `week_merge_peaks` alone in a process of its own, so the heap counts the merge and nothing else (Q-1841).
#[test]
fn a_week_merge_allocates_under_256_mib_on_the_heavy_shapes() {
    let name = format!(
        "{}::week_merge_peaks",
        module_path!().split_once("::").expect("in a crate").1
    );
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "--ignored",
            "--test-threads=1",
            "--nocapture",
            &name,
        ])
        .env(ALLOC_CHILD, "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
    eprintln!("{text}");
}

#[test]
#[ignore = "run alone by a_week_merge_allocates_under_256_mib_on_the_heavy_shapes"]
fn week_merge_peaks() {
    if std::env::var_os(ALLOC_CHILD).is_none() {
        return;
    }
    let heap = crate::heap();
    let mut over = Vec::new();
    for (tag, segs) in heavy_shapes() {
        let dir = temp_dir(&format!("merge-peak-{tag}"));
        let (sa, weeks) = (SetAside::new(vec![]), BTreeSet::new());
        let base = input(&dir, &sa, &weeks);
        let mut by_week: BTreeMap<i64, Vec<MergeInput>> = BTreeMap::new();
        let mut bytes: BTreeMap<i64, u64> = BTreeMap::new();
        for (k, cand) in put_all(&dir, &segs).into_iter().enumerate() {
            let i = RunInput {
                first_file_id: 1_000 * (k as u64 + 1),
                run_id: None,
                ..base
            };
            for o in run(&i, &[cand]).unwrap() {
                let to = final_path(&dir, o.id.generation, o.id.file_id);
                std::fs::rename(&o.path, &to).unwrap();
                let w = o.layout.period_start.div_euclid(7 * DAY) * 7 * DAY;
                *bytes.entry(w).or_default() += std::fs::metadata(&to).unwrap().len();
                by_week.entry(w).or_default().push(MergeInput {
                    generation: o.id.generation,
                    file_id: o.id.file_id,
                });
            }
        }
        for (w, mut files) in by_week {
            files.sort_by_key(|f| (f.generation, f.file_id));
            let i = RunInput {
                first_file_id: 1 << 40,
                run_id: None,
                ..base
            };
            let start = heap.current_usage();
            heap.reset_peak_usage();
            let out = merge(&i, &files, Level::Week, (w, 7 * DAY)).unwrap();
            let peak = heap.peak_usage().saturating_sub(start) as u64;
            let inputs = bytes[&w];
            eprintln!(
                "{tag}: week {}, {} inputs, {inputs} bytes in, allocated {peak}",
                w / DAY,
                files.len()
            );
            if peak > 256 << 20 {
                over.push((tag, inputs, peak));
            }
            for o in out {
                std::fs::remove_file(o.path).unwrap();
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    assert!(over.is_empty(), "above 256 MiB: {over:?}");
}
