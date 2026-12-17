//! The `chunk_cost` example's read shapes run at a small size, at both compaction settings, and agree on what they read.

#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "../examples/chunk_cost.rs"]
mod example;

#[test]
fn read_shapes_return_the_same_rows_with_compaction_off_and_on() {
    let dir = std::env::temp_dir().join(format!("kvik-query-shapes-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let a = example::Args {
        dir: dir.clone(),
        series: 2,
        seconds: 0,
        seal: 0,
        reps: 0,
        reads: true,
        hours: 3,
        runs: 2,
    };
    let off = example::shapes(&a, false);
    let on = example::shapes(&a, true);
    let _ = std::fs::remove_dir_all(&dir);
    let fixed = |v: &[example::Timed]| v.iter().map(|t| t.corrected).collect::<Vec<_>>();
    // S4, S6 and S5 see the 60 corrections; S11 as of the position or time before them sees none.
    assert_eq!(fixed(&off)[..6], [60, 60, 60, 0, 0, 0]);
    assert_eq!(fixed(&on), fixed(&off));
    let rows = |v: &[example::Timed]| v.iter().map(|t| t.rows).collect::<Vec<_>>();
    let (off, on) = (rows(&off), rows(&on));
    // S4, S6, S5, S10, S11 by position, S11 by time, then rows compacted.
    assert_eq!(off[..6], [3_600, 3 * 3_600, 3 * 3_600, 1, 3_600, 3_600]);
    assert_eq!(on[..6], off[..6]);
    assert_eq!(off[6], 0);
    assert!(on[6] >= 3 * 3_600 * 2 * 9 / 10, "compacted {}", on[6]);
}
