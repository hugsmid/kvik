//! Heap peak of writing a part, counted by the allocator (design tree-memory section 10 step 4, premise P3): a
//! one-day part of 38 five-second gauges, written whole by `Part::encode` (bytes and the re-decode) and streamed.
//! One test in this binary, so no other thread allocates while it counts.

mod files;

use files::*;
use kvik_tree::Kind;
use kvik_tree::part::{Entry, Part, Run, write_part};

#[global_allocator]
static ALLOC: peak_alloc::PeakAlloc = peak_alloc::PeakAlloc;

fn quarter_run(series: u64) -> Run {
    let w = width(2);
    Run {
        series,
        level: 2,
        entries: (0..96)
            .map(|i| Entry {
                start: T0 + i * w,
                stale: false,
                as_of: pos(3, 50_000 + i as u64),
                node: Some(node(Kind::Gauge, T0 + i * w, w, 180, i as u32)),
            })
            .collect(),
    }
}

#[test]
fn streaming_a_day_part_peaks_at_a_run_not_at_the_part() {
    let mut p = empty_part();
    p.runs = (0..38u64)
        .flat_map(|s| [minute_run(s), quarter_run(s)])
        .collect();
    let one_run = write_part(
        &Part {
            runs: vec![p.runs[0].clone()],
            ..empty_part()
        },
        Vec::new(),
    )
    .unwrap()
    .1
    .len();

    let held = ALLOC.current_usage();
    ALLOC.reset_peak_usage();
    let bytes = p.encode().unwrap();
    let whole_peak = ALLOC.peak_usage() - held;
    let file = bytes.len();
    drop(bytes);

    let held = ALLOC.current_usage();
    ALLOC.reset_peak_usage();
    write_part(&p, std::io::sink()).unwrap();
    let stream_peak = ALLOC.peak_usage() - held;

    println!(
        "file {file} B, largest run {one_run} B, encode peak {whole_peak} B ({:.1} x file), stream peak \
         {stream_peak} B ({:.2} x file)",
        whole_peak as f64 / file as f64,
        stream_peak as f64 / file as f64
    );
    assert!(
        stream_peak <= 3 * one_run + (256 << 10),
        "stream peak {stream_peak} against a run of {one_run}"
    );
    assert!(
        stream_peak * 10 < file,
        "stream peak {stream_peak} against the file {file}"
    );
}
