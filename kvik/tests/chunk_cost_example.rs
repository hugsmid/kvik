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
    let off = example::shapes(&a, example::Arm::Off);
    let on = example::shapes(&a, example::Arm::On);
    let _ = std::fs::remove_dir_all(&dir);
    let fixed = |v: &[example::Timed]| v.iter().map(|t| t.corrected).collect::<Vec<_>>();
    // S4, S6 and S5 see the 60 corrections; S11 as of the position or time before them sees none.
    assert_eq!(fixed(&off)[..8], [60, 60, 60, 0, 0, 0, 60, 60]);
    assert_eq!(fixed(&on)[..8], fixed(&off)[..8]);
    let rows = |v: &[example::Timed]| v.iter().map(|t| t.rows).collect::<Vec<_>>();
    let (off, on) = (rows(&off), rows(&on));
    // S4, S6, S5, S10, S11 by position, S11 by time, S6 and S5 at the least cap, then rows compacted.
    let read = [
        3_600,
        3 * 3_600,
        3 * 3_600,
        1,
        3_600,
        3_600,
        3 * 3_600,
        3 * 3_600,
    ];
    assert_eq!(off[..8], read);
    assert_eq!(on[..8], read);
    assert_eq!(off[8], 0);
    // Rows compacted, rows not compacted, lag: this small store settles fully.
    assert!(on[8] >= 3 * 3_600 * 2, "compacted {}", on[8]);
    assert_eq!(on[9..], [0, 0]);
}
