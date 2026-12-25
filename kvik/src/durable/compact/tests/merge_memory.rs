//! The heap a week merge allocates on the worst shapes, counted by the allocator, against `maintenance.memory`
//! (Q-7672).

use std::collections::{BTreeMap, BTreeSet};

use kvik_chunk::file::Level;
use kvik_log::facts::Value;
use kvik_log::setaside::SetAside;

use super::super::final_path;
use super::super::merge::{MergeInput, merge};
use super::super::run::{MINIMAL_MEMORY, RunInput, run};
use super::task::{Segments, heavy_shapes, put_all, shape};
use super::{DAY, input, reading, temp_dir};

const ALLOC_CHILD: &str = "KVIK_MERGE_ALLOC_CHILD";

/// Runs `week_merge_peaks` alone in a process of its own, so the heap counts the merge and nothing else (Q-1841).
#[test]
fn a_week_merge_stays_within_maintenance_memory_when_its_rows_double() {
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

/// The heavy shapes, and one series of twice the rows.
fn shapes() -> Vec<(&'static str, Segments)> {
    let mut v = heavy_shapes();
    v.push((
        "one-series-doubled",
        shape(700, 1_000, |b, k| {
            reading(1, 399 * DAY + (b * 1_000 + k) as i64 * 100, Value::F64(k))
        }),
    ));
    v
}

#[test]
#[ignore = "run alone by a_week_merge_stays_within_maintenance_memory_when_its_rows_double"]
fn week_merge_peaks() {
    if std::env::var_os(ALLOC_CHILD).is_none() {
        return;
    }
    let heap = crate::heap();
    let mut over = Vec::new();
    let mut peaks: BTreeMap<&str, u64> = BTreeMap::new();
    for (tag, segs) in shapes() {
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
            let most = peaks.entry(tag).or_default();
            *most = peak.max(*most);
            if peak > MINIMAL_MEMORY {
                over.push((tag, inputs, peak));
            }
            for o in out {
                std::fs::remove_file(o.path).unwrap();
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    assert!(over.is_empty(), "above the cap: {over:?}");
    let (one, two) = (peaks["one-series"], peaks["one-series-doubled"]);
    assert!(
        two < one + one / 10,
        "{one} bytes, {two} with twice the rows"
    );
}
