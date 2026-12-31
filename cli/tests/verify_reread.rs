//! `kvik verify` on the log directory (`format.md` A.18) of a store whose sealed segment was sealed again over a
//! recorded loss, or taken away, while the writer ran: the directory read again leaves no group file that describes
//! the old one.

#[path = "../../log/tests/dirs_rig/mod.rs"]
mod dirs_rig;

use dirs_rig::*;
use kvik::Timestamp;
use kvik::env::{Env, ManualClock as KvikClock};

/// The A.18 errors `verify` reports on a copy of the store.
fn a18_errors(fs: &MemFs) -> Vec<String> {
    let mut env = Env::test(KvikClock::new(Timestamp(T0 + 3_600_000_000_000)));
    env.fs = Arc::new(fs.snapshot());
    env.background_timers = false;
    let args = ["verify", "--no-lease", "--format", "jsonl"].map(String::from);
    let mut out = Vec::new();
    let _ = kvik_cli::run(&args, Some(dir()), env, &mut out);
    let out = String::from_utf8(out).unwrap();
    assert!(
        out.contains("derived/logdir-"),
        "the log directory is checked"
    );
    out.lines()
        .filter(|l| l.contains("\"A.18\"") && !l.contains("\"result\":\"ok\""))
        .map(String::from)
        .collect()
}

fn opened(fs: MemFs) -> Rig {
    let mut r = Rig::on(fs, cfg(), 1);
    r.settle();
    r
}

/// The segment `k` changed; without a reread `verify` finds its group file wrong, unless it was taken away.
fn changed(base: &MemFs, k: usize, shape: Shape) -> Rig {
    let r = opened(base.snapshot());
    assert_eq!(a18_errors(&r.fs), Vec::<String>::new());
    let file_id = r.sealed()[k].file_id;
    change(&r.fs, file_id, shape);
    let found = a18_errors(&r.fs);
    assert_eq!(found.is_empty(), shape == Shape::Gone, "{shape:?}");
    let group = |l: &String| l.contains("derived/logdir-") && l.contains("disagrees with segment");
    assert!(found.iter().all(group), "{found:?}");
    r.hook.reread.store(true, Ordering::SeqCst);
    r
}

#[test]
fn verify_reports_no_a18_error_after_a_reread_with_no_restart() {
    let base = two_groups().fs;
    for k in [100, logdir::GROUP_SEGMENTS + 1] {
        for shape in SHAPES {
            let mut r = changed(&base, k, shape);
            r.run();
            assert_eq!(a18_errors(&r.fs), Vec::<String>::new(), "{shape:?}, {k}");
            ingest(&mut r, 40, 90_000_000);
            r.settle();
            assert_eq!(a18_errors(&r.fs), Vec::<String>::new(), "{shape:?}, {k}");
        }
    }
}

#[test]
fn verify_reports_no_a18_error_after_a_crash_in_a_reread_and_a_start() {
    let base = {
        let mut r = Rig::new(cfg());
        ingest(&mut r, 400, 0);
        r.settle();
        r.fs
    };
    for shape in SHAPES {
        let ops = {
            let mut r = changed(&base, 5, shape);
            r.fs.clear_ops();
            r.run();
            r.fs.ops().len()
        };
        assert!(ops > 5);
        for n in 0..=ops {
            for power in [false, true] {
                let mut r = changed(&base, 5, shape);
                r.fs.crash_after(n);
                let (now, wall) = (r.clock.monotonic(), r.clock.wall());
                let synced = r.w.as_ref().unwrap().stats().mark_synced;
                let d = r.dirs.as_mut().unwrap();
                while !r.fs.crashed() {
                    d.run(synced, now, wall);
                    if d.started() {
                        break;
                    }
                }
                if power {
                    r.fs.power_loss_partial(n as u64);
                    r.boot += 1;
                } else {
                    r.fs.restart();
                }
                r.open();
                r.settle();
                let what = format!("{shape:?}, write {n}, power loss {power}");
                assert_eq!(a18_errors(&r.fs), Vec::<String>::new(), "{what}");
            }
        }
    }
}
