//! A crash at every operation of a seal that finds a file under its segment's name (`format.md` A.4 Sealing, A.12):
//! the file is kept under exactly one name, no fact is lost and the segment is sealed once.
mod dirs_rig;

use dirs_rig::*;
use kvik_log::fs::{FaultOp, OpenMode, aside_name};
use kvik_log::writer::SealJob;

/// The operations of such a seal: the blocks, the length, the sync; the name taken, the move, its sync; the name, its
/// sync.
const OPS: usize = 8;

fn path(n: SegmentName) -> PathBuf {
    dir().join("log").join(n.to_string())
}

#[derive(Clone, Copy, Debug)]
enum After {
    Restart,
    PowerLoss,
    Partial(u64),
}

const AFTER: [After; 8] = [
    After::Restart,
    After::PowerLoss,
    After::Partial(1),
    After::Partial(2),
    After::Partial(3),
    After::Partial(4),
    After::Partial(5),
    After::Partial(6),
];

/// What lies under the name.
#[derive(Clone, Copy, Debug)]
enum Foreign {
    Copy,
    Changed,
    Garbage,
}

/// A store with a full segment about to be sealed, and `foreign` under its name; its facts.
fn pending(foreign: Foreign) -> (Rig, SealJob, SegmentName, Vec<u8>, Batches) {
    let mut r = Rig::new(cfg());
    ingest(&mut r, 60, 0);
    r.settle();
    let job = loop {
        r.submit(vec![fact(1, 5_000_000, Quality::Good)]);
        let (now, wall) = (r.clock.monotonic(), r.clock.wall());
        let w = r.w.as_mut().unwrap();
        w.step(now, wall, &mut r.q);
        if let Some(req) = w.segment_request(wall) {
            let s = create_segment(&r.fs, &req, &w.halt());
            w.segment_created(s);
        }
        if let Some(job) = w.take_seal_jobs(now).pop() {
            break job;
        }
        r.clock.advance(7 * MS);
    };
    let facts = batches(&r.fs);
    let sealed =
        r.fs.paths()
            .into_iter()
            .find(|p| p.extension().is_some_and(|e| e == "kvl"))
            .unwrap();
    let mut bytes = r.fs.read(&sealed).unwrap();
    match foreign {
        Foreign::Copy => {}
        Foreign::Changed => *bytes.last_mut().unwrap() ^= 1,
        Foreign::Garbage => bytes = vec![0xEE; 700],
    }
    let n = SegmentName {
        generation: 0,
        file_id: job.file_id(),
        sealed: true,
    };
    let f = r.fs.open(&path(n), OpenMode::CreateNew).unwrap();
    f.write_at(&bytes, 0).unwrap();
    f.sync_all().unwrap();
    drop(f);
    r.fs.sync_dir(&dir().join("log")).unwrap();
    (r, job, n, bytes, facts)
}

/// Stops the writer, brings the file system back as `after` says, starts again and checks the store.
fn recovers(
    mut r: Rig,
    job: SealJob,
    after: After,
    (n, foreign, facts): (SegmentName, Vec<u8>, Batches),
    what: &str,
) {
    drop(job);
    r.dirs = None;
    r.w = None;
    match after {
        After::Restart => r.fs.restart(),
        After::PowerLoss => r.fs.power_loss(),
        After::Partial(seed) => r.fs.power_loss_partial(seed),
    }
    if !matches!(after, After::Restart) {
        r.boot = [2; 16];
        r.fs.restart();
    }
    // A copy has its original beside it.
    let files = |r: &Rig| {
        let same = |p: &PathBuf| r.fs.read(p).as_ref() == Some(&foreign);
        r.fs.paths().into_iter().filter(same).count()
    };
    let want = if what.starts_with("Copy") { 2 } else { 1 };
    assert_eq!(files(&r), want, "{what}");
    r.open();
    ingest(&mut r, 60, 9_000_000);
    r.settle();
    let kept = dir().join("log").join(aside_name(&n.to_string(), 0));
    assert_eq!(r.fs.read(&kept).as_ref(), Some(&foreign), "{what}");
    assert_eq!(files(&r), want, "{what}");
    let now = batches(&r.fs);
    for b in &facts {
        assert_eq!(now.iter().filter(|x| *x == b).count(), 1, "{what}: {}", b.0);
    }
    let unsealed = SegmentName { sealed: false, ..n };
    assert!(r.fs.read(&path(unsealed)).is_none(), "{what}");
    let sealed = r.sealed();
    let own = sealed.iter().filter(|s| s.file_id == n.file_id);
    assert_eq!(own.count(), 1, "{what}");
    assert_eq!(r.w.as_ref().unwrap().fault(), None, "{what}");
}

#[test]
fn a_crash_at_any_operation_of_the_seal_keeps_the_file_and_every_fact() {
    for foreign in [Foreign::Copy, Foreign::Changed, Foreign::Garbage] {
        for n in 0..=OPS {
            for after in AFTER {
                let what = format!("{foreign:?}, {n} operations, {after:?}");
                let (r, job, name, bytes, facts) = pending(foreign);
                r.fs.clear_ops();
                r.fs.crash_after(n);
                let halt = r.w.as_ref().unwrap().halt();
                let done = seal_segment_described(&r.fs, &job, &halt);
                assert_eq!(done.is_ok(), n == OPS, "{what}");
                assert_eq!(r.fs.ops().len(), n, "{what}");
                recovers(r, job, after, (name, bytes, facts), &what);
            }
        }
    }
}

/// The clean-up after an error runs here, which a crash stops too.
#[test]
fn a_fault_at_any_step_after_the_file_is_found_keeps_it_and_every_fact() {
    for (op, at, skip) in [
        (FaultOp::Rename, ".aside-", 0),
        (FaultOp::RenameFlush, ".aside-", 0),
        (FaultOp::SyncDir, "store/log", 0),
        (FaultOp::Rename, ".kvl", 2),
        (FaultOp::SyncDir, "store/log", 1),
    ] {
        for after in AFTER {
            let what = format!("{op:?} {at} {skip}, {after:?}");
            let (r, job, name, bytes, facts) = pending(Foreign::Changed);
            r.fs.fail_nth(op, at, skip, std::io::ErrorKind::Other);
            let halt = r.w.as_ref().unwrap().halt();
            let done = seal_segment_described(&r.fs, &job, &halt);
            assert_eq!(done.is_ok(), op == FaultOp::RenameFlush, "{what}");
            recovers(r, job, after, (name, bytes, facts), &what);
        }
    }
}

/// A start that removes the unused unsealed segment the file lies beside (Q-13691).
#[test]
fn a_crash_at_any_operation_of_a_start_that_keeps_a_file_aside_keeps_it() {
    let stopped = || {
        let mut r = Rig::new(cfg());
        ingest(&mut r, 60, 0);
        r.settle();
        let now = r.clock.monotonic();
        r.w.as_mut().unwrap().shutdown(now).unwrap();
        (r.dirs, r.w) = (None, None);
        let log = dir().join("log");
        let open = |p: &PathBuf| p.extension().is_some_and(|e| e == "open");
        let ahead = r.fs.paths().into_iter().filter(open).max().unwrap();
        let at = ahead.with_extension("kvl");
        let f = r.fs.open(&at, OpenMode::CreateNew).unwrap();
        f.write_at(&[0xEE; 700], 0).unwrap();
        f.sync_all().unwrap();
        drop(f);
        r.fs.sync_dir(&log).unwrap();
        r.cfg.segment_size *= 2;
        r.fs.clear_ops();
        (r, ahead, at)
    };
    let kept =
        |at: &PathBuf| at.with_file_name(aside_name(at.file_name().unwrap().to_str().unwrap(), 0));
    let (mut r, ahead, at) = stopped();
    r.open();
    let ops = r.fs.ops().len();
    assert!(r.fs.read(&kept(&at)).is_some() && r.fs.read(&ahead).is_none());
    for n in 0..=ops {
        for after in AFTER {
            let what = format!("{n} operations, {after:?}");
            let (mut r, _, at) = stopped();
            let facts = batches(&r.fs);
            r.fs.crash_after(n);
            let store = kvik_log::store::StoreDir::open(Arc::new(r.fs.clone()), &dir(), None);
            if let Ok(store) = store {
                let (mono, wall) = (r.clock.monotonic(), r.clock.wall());
                drop(LogWriter::open(
                    store,
                    r.cfg.clone(),
                    Some(r.boot),
                    mono,
                    wall,
                ));
            }
            match after {
                After::Restart => r.fs.restart(),
                After::PowerLoss => r.fs.power_loss(),
                After::Partial(seed) => r.fs.power_loss_partial(seed),
            }
            if !matches!(after, After::Restart) {
                r.boot = [2; 16];
                r.fs.restart();
            }
            for _ in 0..2 {
                r.open();
                assert_eq!(r.w.as_ref().unwrap().fault(), None, "{what}");
                let there = [&at, &kept(&at)].map(|p| r.fs.read(p));
                assert_eq!(there, [None, Some(vec![0xEE; 700])], "{what}");
            }
            assert_eq!(batches(&r.fs)[..facts.len()], facts, "{what}");
        }
    }
}
