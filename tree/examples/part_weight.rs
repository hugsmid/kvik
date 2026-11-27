//! Heap held by a decoded part and by a publish of it, against its file size: what a block cache must count per
//! part, and what a whole-part write holds. Usage:
//! `cargo run --release -p kvik-tree --example part_weight -- <part file>...`. One line per part: bytes, entries,
//! decoded heap, decode peak, encode peak above the decoded part, and the largest run's entries with its estimated
//! encoded size (its share of the entries times the file size).

#![forbid(unsafe_code)]

use kvik_tree::part::Part;

#[global_allocator]
static ALLOC: peak_alloc::PeakAlloc = peak_alloc::PeakAlloc;

fn main() {
    println!(
        "file bytes entries decoded_heap decode_peak encode_peak largest_run_entries largest_run_est_bytes"
    );
    for path in std::env::args().skip(1) {
        let bytes = std::fs::read(&path).expect("read part");
        let base = ALLOC.current_usage();
        ALLOC.reset_peak_usage();
        let part = match Part::decode(&bytes) {
            Ok(p) => p,
            Err(e) => {
                println!("{path} refused: {e}");
                continue;
            }
        };
        let decoded = ALLOC.current_usage() - base;
        let decode_peak = ALLOC.peak_usage() - base;
        let held = ALLOC.current_usage();
        ALLOC.reset_peak_usage();
        let again = part.encode().expect("re-encode");
        let encode_peak = ALLOC.peak_usage() - held;
        assert_eq!(again, bytes, "a decoded part encodes to its bytes");
        drop(again);
        let entries: usize = part.runs.iter().map(|r| r.entries.len()).sum();
        let largest = part.runs.iter().map(|r| r.entries.len()).max().unwrap_or(0);
        let est = largest as f64 / entries.max(1) as f64 * bytes.len() as f64;
        let name = std::path::Path::new(&path)
            .file_name()
            .map_or(path.clone(), |n| n.to_string_lossy().into());
        println!(
            "{name} {} {entries} {decoded} {decode_peak} {encode_peak} {largest} {est:.0}",
            bytes.len()
        );
    }
}
