//! The `chunk_cost` example's read shapes run at a small size, at both compaction settings, and agree on what they read.

#![forbid(unsafe_code)]

use kvik_log::fs::{Fs, OpenMode, StdFs};

#[allow(dead_code)]
#[path = "../examples/chunk_cost.rs"]
mod example;

#[test]
fn read_shapes_return_the_same_rows_with_compaction_off_on_and_released() {
    let dir = std::env::temp_dir().join(format!("kvik-query-shapes-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let drops = drops_cached_pages(&dir);
    let a = example::Args {
        dir: dir.clone(),
        series: 2,
        seconds: 0,
        seal: 0,
        reps: 0,
        reads: true,
        hours: 3,
        runs: 2,
        before_open: Some(format!(
            "find '{d}' -name '*.lease' | wc -l >> '{d}/opens'",
            d = dir.display()
        )),
    };
    let off = example::shapes(&a, example::Arm::Off);
    let on = example::shapes(&a, example::Arm::On);
    let released = example::shapes(&a, example::Arm::Released);
    let opens = std::fs::read_to_string(dir.join("opens")).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    // Q-11090: the hook runs before each of an arm's two reader opens, with no store or reader holding a lease.
    assert_eq!(opens.split_whitespace().collect::<Vec<_>>(), ["0"; 6]);
    let fixed = |v: &[example::Timed]| v.iter().map(|t| t.corrected).collect::<Vec<_>>();
    // S4, S6 and S5 see the 60 corrections; S11 as of the position or time before them sees none.
    assert_eq!(fixed(&off)[..8], [60, 60, 60, 0, 0, 0, 60, 60]);
    assert_eq!(fixed(&on)[..8], fixed(&off)[..8]);
    assert_eq!(fixed(&released)[..8], fixed(&off)[..8]);
    let rows = |v: &[example::Timed]| v.iter().map(|t| t.rows).collect::<Vec<_>>();
    let (off, on, released) = (rows(&off), rows(&on), rows(&released));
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
    assert_eq!(released[..8], read);
    assert_eq!(off[8], 0);
    // Rows compacted, rows not compacted, lag: this small store settles fully.
    assert!(on[8] >= 3 * 3_600 * 2, "compacted {}", on[8]);
    assert_eq!(on[9..], [0, 0]);
    assert_eq!(released[9..11], [0, 0]);
    // Spec §7 Release, Q-4331: where the platform drops cached pages every hour segment is released before S11 by
    // time; where it cannot, a read-back keeps its cache and nothing is released.
    if drops {
        assert!(released[11] >= 3, "released {}", released[11]);
        assert_eq!(released[12], 0);
    } else {
        assert_eq!(released[11], 0);
        assert!(released[12] >= 1, "kept {}", released[12]);
    }
}

fn drops_cached_pages(dir: &std::path::Path) -> bool {
    let p = dir.join("cache-probe");
    let f = StdFs.open(&p, OpenMode::CreateNew).unwrap();
    f.write_at(&[7; 4096], 0).unwrap();
    f.sync_all().unwrap();
    let drops = f.drop_cache().unwrap();
    drop(f);
    StdFs.remove_file(&p).unwrap();
    drops
}

#[test]
fn a_failing_before_open_command_stops_the_read_arm() {
    let dir = std::env::temp_dir().join(format!("kvik-query-hook-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let a = example::Args {
        dir: dir.clone(),
        series: 1,
        seconds: 0,
        seal: 0,
        reps: 0,
        reads: true,
        hours: 1,
        runs: 1,
        before_open: Some("exit 3".into()),
    };
    let run = std::panic::catch_unwind(|| example::shapes(&a, example::Arm::Off).len());
    let _ = std::fs::remove_dir_all(&dir);
    let msg = run.unwrap_err();
    let msg = msg
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| msg.downcast_ref::<&str>().copied());
    assert!(
        msg.is_some_and(|m| m.contains("--before-open command failed")),
        "{msg:?}"
    );
}

#[test]
fn before_open_is_parsed_into_the_hook_command() {
    let a = example::parse(
        ["--reads", "--before-open", "x"]
            .map(String::from)
            .into_iter(),
    );
    assert_eq!(a.before_open.as_deref(), Some("x"));
    assert!(a.reads);
}
