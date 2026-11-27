//! Fault points of parts streamed to their files (design tree-memory section 10 step 4): a write, sync or rename
//! failing anywhere in a part leaves no temporary file and no unlisted part, the root as it was, and the next
//! checkpoint whole.

use std::io;

use kvik_log::fs::FaultOp;

use super::tests::{S, World, pos};
use super::*;
use crate::level::MINUTE;
use crate::part::Entry;

/// Two UTC days of a 20 s series: two parts, the first with a minute run of more than one nodes block.
fn two_days() -> World {
    let mut w = World::new();
    let facts: Vec<(u64, i64, Option<f64>)> = (0..4_500i64)
        .map(|i| (0, i * 20 * S, Some((i % 97) as f64 / 4.0)))
        .chain([(1, DAY + 3_600 * S, Some(2.0))])
        .collect();
    w.append(&facts);
    w.sync();
    w
}

fn kvt_files(w: &World) -> usize {
    w.tree_files()
        .iter()
        .filter(|(p, _)| p.extension().is_some_and(|e| e == "kvt"))
        .count()
}

fn after_a_failed_checkpoint(mut w: World, r: Result<(), WriteError>) {
    assert_eq!(w.temporaries(), 0, "a failed part leaves no temporary file");
    assert_eq!(kvt_files(&w), 0, "no part outlives a failed checkpoint");
    assert_eq!(w.files.as_ref().unwrap().root().seq, 0, "{r:?}");
    w.check();
    w.fs.restart();
    w.checkpoint()
        .expect("the next checkpoint on a working file system");
    assert_eq!(kvt_files(&w), 2);
    w.check();
}

#[test]
fn a_write_failing_at_any_point_of_any_part_fails_the_checkpoint_cleanly() {
    let mut failed = 0;
    for n in 0.. {
        let mut w = two_days();
        w.fs.fail_nth(FaultOp::Write, ".kvt.tmp", n, io::ErrorKind::Other);
        let r = w.checkpoint();
        if r.is_ok() {
            break;
        }
        assert!(
            matches!(r, Err(WriteError::Io { op: "write", .. })),
            "{r:?}"
        );
        failed += 1;
        after_a_failed_checkpoint(w, r);
    }
    assert!(failed >= 8, "only {failed} writes in two parts");
}

#[test]
fn a_part_sync_or_rename_failing_fails_the_checkpoint_cleanly() {
    for (op, n) in [
        (FaultOp::Sync, 0),
        (FaultOp::Sync, 1),
        (FaultOp::Rename, 0),
        (FaultOp::Rename, 1),
        (FaultOp::Create, 1),
    ] {
        let mut w = two_days();
        w.fs.fail_nth(op, ".kvt", n, io::ErrorKind::Other);
        let r = w.checkpoint();
        assert!(matches!(r, Err(WriteError::Io { .. })), "{op:?} {n}: {r:?}");
        after_a_failed_checkpoint(w, r);
    }
}

#[test]
fn a_root_write_failing_removes_the_parts_already_renamed() {
    let mut w = two_days();
    w.fs.fail_nth(FaultOp::Write, ".kvr.tmp", 0, io::ErrorKind::Other);
    let r = w.checkpoint();
    assert!(
        matches!(r, Err(WriteError::Io { op: "write", .. })),
        "{r:?}"
    );
    after_a_failed_checkpoint(w, r);
}

#[test]
fn a_new_part_refused_or_dropped_mid_stream_leaves_no_temporary_file() {
    let w = two_days();
    let f = w.files.as_ref().unwrap();
    let mut head = crate::part::Part {
        header: kvik_log::header::FileHeader::new(crate::part::KIND, 1, 99, 0, [7; 16]),
        seq: 1,
        class: crate::part::Class::Delta,
        period_start: 0,
        period_len: DAY as u64,
        through: pos(1),
        levels: LEVELS.to_vec(),
        runs: Vec::new(),
    }
    .head();
    let e = |start| Entry {
        start,
        stale: true,
        as_of: pos(1),
        node: None,
    };
    let mut p = f.new_part(head.clone()).unwrap();
    p.push(0, 1, &e(0)).unwrap();
    assert_eq!(w.temporaries(), 1);
    let r = p.push(0, 1, &e(-MINUTE));
    assert!(matches!(r, Err(WriteError::Encode(_))), "{r:?}");
    drop(p);
    assert_eq!(w.temporaries(), 0);
    let mut p = f.new_part(head.clone()).unwrap();
    p.push(0, 1, &e(0)).unwrap();
    drop(p);
    assert_eq!(w.temporaries(), 0);
    head.period_len = 0;
    assert!(matches!(f.new_part(head), Err(WriteError::Encode(_))));
    assert_eq!(w.temporaries(), 0);
}

#[test]
fn a_finished_part_is_the_encoders_bytes_under_its_name() {
    let w = two_days();
    let f = w.files.as_ref().unwrap();
    let part = crate::part::Part {
        header: kvik_log::header::FileHeader::new(crate::part::KIND, 1, 42, 0, [7; 16]),
        seq: 1,
        class: crate::part::Class::Delta,
        period_start: 0,
        period_len: DAY as u64,
        through: pos(1),
        levels: LEVELS.to_vec(),
        runs: vec![crate::part::Run {
            series: 3,
            level: 2,
            entries: vec![Entry {
                start: 0,
                stale: true,
                as_of: pos(1),
                node: None,
            }],
        }],
    };
    let written = f.write_parts(std::slice::from_ref(&part)).unwrap();
    let bytes = w.fs.read(&f.dir().join(part_name(1, 42))).unwrap();
    assert_eq!(bytes, part.encode().unwrap());
    assert_eq!(written[0].part_ref(), crate::set::part_ref(&part, &bytes));
    assert_eq!(w.temporaries(), 0);
}
