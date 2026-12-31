//! The log directory read again in a run (`format.md` A.18 Crash and rebuild), after a sealed segment was sealed again
//! over a recorded loss or taken away: it ends as a new start's, at any crash and with seals handed over meanwhile.

mod dirs_rig;

use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;

use dirs_rig::*;
use kvik_log::fs::FaultOp;
use kvik_log::mark::ResetStamp;

/// A store with one group, not full.
fn small() -> MemFs {
    static BASE: OnceLock<MemFs> = OnceLock::new();
    let base = BASE.get_or_init(|| {
        let mut r = Rig::new(cfg());
        ingest(&mut r, 400, 0);
        r.settle();
        r.fs
    });
    base.snapshot()
}

/// A store with a full group and an open one.
fn large() -> MemFs {
    static BASE: OnceLock<MemFs> = OnceLock::new();
    BASE.get_or_init(|| two_groups().fs).snapshot()
}

fn rig_on(fs: MemFs, series_bytes: u64) -> Rig {
    let mut r = Rig::on(fs, cfg(), series_bytes);
    r.settle();
    assert!(r.dirs.as_ref().unwrap().started());
    r
}

fn rig(fs: MemFs) -> Rig {
    rig_on(fs, 1)
}

fn stats(r: &Rig) -> kvik_log::writer::DirectoryStats {
    r.dirs.as_ref().unwrap().stats()
}

fn synced(r: &Rig) -> Position {
    r.w.as_ref().unwrap().stats().mark_synced
}

fn ask(r: &Rig) {
    r.hook.reread.store(true, Ordering::SeqCst);
}

/// One run of the directories at the clock's time.
fn once(r: &mut Rig) -> Option<Duration> {
    let (s, now, wall) = (synced(r), r.clock.monotonic(), r.clock.wall());
    r.dirs.as_mut().unwrap().run(s, now, wall)
}

/// Seals some segments the directories are not told of yet, and returns their records.
fn seal_more(r: &mut Rig) -> Vec<SegmentRecord> {
    let d = r.dirs.take();
    ingest(r, 80, 50_000_000 + r.clock.monotonic().as_nanos() as i64);
    r.settle();
    r.dirs = d;
    let v = std::mem::take(&mut r.sealed_records);
    assert!(v.len() > 1);
    v
}

fn hand(r: &mut Rig, seals: &[SegmentRecord]) {
    for s in seals {
        r.dirs.as_mut().unwrap().sealed(s.clone());
    }
}

fn root_file(r: &Rig) -> Option<(Frame, Root)> {
    read_latest(&r.fs, &dir(), Family::Root, |b| Root::decode(b, &STORE_ID)).unwrap()
}

/// The log directory is what a new start writes, of the segments there are.
fn assert_as_a_new_start(r: &Rig, what: &str) {
    let d = r.load().unwrap();
    let live = (d.root.clone(), group_of(&d));
    assert_eq!(live, new_start(r, true), "{what}");
    assert_eq!(live, new_start(r, false), "{what}");
    for g in &live.1 {
        assert!(logdir::contiguous(g, &d.root.lost, &d.root.restored));
    }
    let listed: Vec<_> = d.segments().cloned().collect();
    assert_eq!(listed, r.sealed(), "{what}");
    assert!(stale_groups(&r.fs).is_empty(), "{what}");
}

/// The first, one inside the full group, one inside the open group and the newest of the sealed segments.
fn places(r: &Rig) -> [(&'static str, u64); 4] {
    let v = r.sealed();
    assert!(v.len() > logdir::GROUP_SEGMENTS + 3);
    [
        ("first", v[0].file_id),
        ("full group", v[100].file_id),
        ("open group", v[logdir::GROUP_SEGMENTS + 1].file_id),
        ("newest", v[v.len() - 1].file_id),
    ]
}

#[test]
fn a_reread_lists_a_changed_segment_as_a_new_start_does() {
    for shape in SHAPES {
        for place in 0..4 {
            let mut r = rig(large());
            let (name, file_id) = places(&r)[place];
            let what = format!("{shape:?}, {name}");
            let before = (stats(&r), r.load().unwrap().root);
            assert_eq!(before.0.described, 0, "{what}");
            change(&r.fs, file_id, shape);
            let stale = !stale_groups(&r.fs).is_empty();
            assert_eq!(stale, shape != Shape::Gone, "{what}");
            ask(&r);
            r.run();
            r.check_contiguous();
            let after = stats(&r);
            assert_eq!(
                after.described - before.0.described,
                u64::from(shape != Shape::Gone),
                "{what}"
            );
            assert_eq!((after.failed, after.unlisted), (0, 0), "{what}");
            let root = r.load().unwrap().root;
            assert!(root.epoch > before.1.epoch && root.manifest_end > before.1.manifest_end);
            assert_eq!(root.lost.len(), before.1.lost.len() + 1);
            assert_as_a_new_start(&r, &what);
        }
    }
}

/// Runs the reread of one changed segment, with seals handed over after its third step, until it ends or the crash.
fn reread_to_a_crash(place: usize, shape: Shape, crash: Option<usize>) -> Rig {
    let mut r = rig(large());
    let (_, file_id) = places(&r)[place];
    let seals = seal_more(&mut r);
    change(&r.fs, file_id, shape);
    ask(&r);
    r.fs.clear_ops();
    if let Some(n) = crash {
        r.fs.crash_after(n);
    }
    for step in 0.. {
        if step == 3 {
            hand(&mut r, &seals);
        }
        once(&mut r);
        if r.fs.crashed() || r.dirs.as_ref().unwrap().started() {
            assert!(step > 3 || r.fs.crashed());
            return r;
        }
        if crash.is_none() {
            lists_only_what_is_there(&r, "between steps");
        }
    }
    unreachable!()
}

fn lists_only_what_is_there(r: &Rig, what: &str) {
    if let Some(d) = r.load() {
        let sealed = r.sealed();
        assert!(d.segments().all(|s| sealed.contains(s)), "{what}");
    }
}

fn a_crash_at_each_write(place: usize) {
    for shape in SHAPES {
        let whole = reread_to_a_crash(place, shape, None);
        assert_as_a_new_start(&whole, "uninterrupted");
        let ops = whole.fs.ops().len();
        assert!(ops >= 6, "a group, the root and removals: {ops}");
        for n in 0..=ops {
            for power in [false, true] {
                let what = format!("{shape:?}, place {place}, write {n}, power loss {power}");
                let mut r = reread_to_a_crash(place, shape, Some(n));
                if power {
                    r.fs.power_loss_partial(n as u64);
                    r.boot += 1;
                } else {
                    r.fs.restart();
                }
                lists_only_what_is_there(&r, &what);
                r.sealed_records.clear();
                r.open();
                r.settle();
                assert_as_a_new_start(&r, &what);
                if !power {
                    let described = stats(&r).described;
                    // The changed one, and those sealed since the last group file.
                    assert!(described <= 9, "{what}: {described}");
                }
            }
        }
    }
}

#[test]
fn a_crash_at_each_write_of_a_reread_ends_as_a_new_start_does_in_a_full_group() {
    a_crash_at_each_write(1);
}

#[test]
fn a_crash_at_each_write_of_a_reread_ends_as_a_new_start_does_in_the_open_group() {
    a_crash_at_each_write(2);
}

/// The runs a reread of the small store with nothing to describe takes.
fn reread_steps() -> usize {
    let mut r = rig(small());
    ask(&r);
    let steps = (1..).find(|_| {
        once(&mut r);
        r.dirs.as_ref().unwrap().started()
    });
    assert!(steps.unwrap() > 5);
    steps.unwrap()
}

#[test]
fn a_seal_handed_over_at_any_step_of_a_reread_is_listed_and_not_described_again() {
    let steps = reread_steps();
    // `None`: before the reread is asked for.
    for after in std::iter::once(None).chain((0..steps).map(Some)) {
        for late_sync in [false, true] {
            let what = format!("after {after:?} steps, late sync {late_sync}");
            let mut r = rig(small());
            let mark = synced(&r);
            let changed = r.sealed()[5].file_id;
            change(&r.fs, changed, Shape::Head);
            let mut seals = Vec::new();
            let (now, wall) = (r.clock.monotonic(), r.clock.wall());
            let run = |r: &mut Rig| {
                let s = if late_sync { mark } else { synced(r) };
                r.dirs.as_mut().unwrap().run(s, now, wall);
            };
            if after.is_none() {
                seals = seal_more(&mut r);
                hand(&mut r, &seals);
            }
            ask(&r);
            for step in 0..100 {
                if after == Some(step) {
                    seals = seal_more(&mut r);
                    hand(&mut r, &seals);
                    if late_sync {
                        assert!(r.dirs.as_ref().unwrap().waits_for(mark), "{what}");
                    }
                }
                run(&mut r);
            }
            assert!(r.dirs.as_ref().unwrap().started(), "{what}");
            if late_sync {
                assert!(r.dirs.as_ref().unwrap().waits_for(mark), "{what}");
                assert!(r.load().unwrap().root.through <= mark, "{what}");
            }
            once(&mut r);
            assert_as_a_new_start(&r, &what);
            assert_eq!(stats(&r).described, 1, "{what}");
            let newest = r.load().unwrap().segments().last().cloned();
            assert_eq!(newest.as_ref(), seals.last(), "{what}");
        }
    }
}

/// Q-13150.
#[test]
fn a_seal_handed_over_while_losses_cover_all_before_it_does_not_hide_the_earlier_segments() {
    for after in 1..reread_steps() {
        let mut r = rig(small());
        let last = r.sealed().last().unwrap().last_sequence;
        record_loss(&r.fs, 1, (1, last), 64, 64);
        ask(&r);
        for _ in 0..after {
            once(&mut r);
        }
        let seals = seal_more(&mut r);
        hand(&mut r, &seals);
        r.run();
        assert_as_a_new_start(&r, &format!("after {after} steps"));
        assert_eq!(stats(&r).described, 0);
    }
}

#[test]
fn a_reread_asked_again_while_one_runs_begins_again() {
    for after in 0..reread_steps() + 1 {
        let mut r = rig(small());
        let v = r.sealed();
        change(&r.fs, v[3].file_id, Shape::Head);
        ask(&r);
        for _ in 0..after {
            once(&mut r);
        }
        // Below the first change, so that steps that only went on would have passed it.
        change(&r.fs, v[2].file_id, Shape::Tail);
        ask(&r);
        let seals = seal_more(&mut r);
        hand(&mut r, &seals);
        r.run();
        assert_as_a_new_start(&r, &format!("after {after} steps"));
        assert_eq!(stats(&r).described, 2, "each once, after {after} steps");
    }
}

/// A record handed over does not outlive its segment, or the segment as it was sealed first.
#[test]
fn a_segment_sealed_during_a_reread_and_changed_before_the_next_is_listed_as_it_is() {
    for shape in SHAPES {
        for after in 1..reread_steps() {
            let what = format!("{shape:?}, after {after} steps");
            let mut r = rig(small());
            ask(&r);
            for _ in 0..after {
                once(&mut r);
            }
            let seals = seal_more(&mut r);
            hand(&mut r, &seals);
            change(&r.fs, seals.last().unwrap().file_id, shape);
            ask(&r);
            r.run();
            assert_as_a_new_start(&r, &what);
            assert_eq!(
                stats(&r).described,
                u64::from(shape != Shape::Gone),
                "{what}"
            );
        }
    }
}

#[test]
fn a_reread_asked_during_the_first_start_begins_its_steps_again() {
    for after in 0..reread_steps() {
        let mut r = Rig::on(small(), cfg(), 1);
        let v = r.sealed();
        for _ in 0..after {
            once(&mut r);
        }
        assert!(!r.dirs.as_ref().unwrap().started());
        change(&r.fs, v[3].file_id, Shape::Middle);
        ask(&r);
        r.run();
        assert_as_a_new_start(&r, &format!("after {after} steps"));
        assert_eq!(stats(&r).described, 1, "after {after} steps");
    }
}

/// While `broken`, the reread asked for keeps the root there is and asks to run again after its wait; mended, it ends.
fn backs_off(what: &str, broken: impl Fn(&Rig), mend: impl Fn(&Rig)) {
    let mut r = rig(small());
    let file_id = r.sealed()[4].file_id;
    let before = (root_file(&r), stats(&r));
    change(&r.fs, file_id, Shape::Tail);
    broken(&r);
    ask(&r);
    while stats(&r).failed == before.1.failed {
        once(&mut r);
    }
    for _ in 0..20 {
        let wait = once(&mut r).unwrap();
        assert!(!wait.is_zero() && wait <= Duration::from_millis(100));
    }
    assert_eq!(stats(&r).failed, before.1.failed + 1, "{what}: tried once");
    assert_eq!(root_file(&r), before.0, "{what}");
    mend(&r);
    r.clock.advance(Duration::from_millis(100));
    r.run();
    assert_eq!(stats(&r).failed, before.1.failed + 1, "{what}");
    assert_as_a_new_start(&r, what);
}

#[test]
fn a_reread_that_cannot_read_the_manifest_backs_off_and_keeps_the_old_root() {
    backs_off(
        "unread",
        |r| r.fs.fail_reads(Some("MANIFEST")),
        |r| r.fs.fail_reads(None),
    );
    let path = dir().join("MANIFEST");
    let flip = |r: &Rig| {
        let b = r.fs.read(&path).unwrap()[..64].to_vec();
        r.fs.poke(&path, 0, &b.iter().map(|x| x ^ 0xff).collect::<Vec<_>>());
    };
    backs_off("undecoded", flip, flip);
}

#[test]
fn a_reread_that_cannot_list_the_segments_backs_off_and_keeps_the_old_root() {
    let fail = |r: &Rig| {
        let kind = std::io::ErrorKind::PermissionDenied;
        r.fs.fail_nth(FaultOp::ReadDir, "store/log", 0, kind);
    };
    backs_off("log/", fail, |_| {});
}

/// Sealed bytes above the series directory's `through`.
fn uncovered(r: &Rig) -> u64 {
    let through = r.series().unwrap().1.through;
    let above = r.sealed().into_iter().filter(|s| s.last() > through);
    above.map(|s| s.len).sum()
}

#[test]
fn a_reread_does_not_count_uncovered_bytes_twice() {
    let bound = 64 << 10;
    let mut r = rig_on(small(), bound);
    for k in 1.. {
        ingest(&mut r, 5, k * 60_000_000);
        r.settle();
        if (bound / 2..bound * 3 / 4).contains(&uncovered(&r)) {
            break;
        }
        assert!(k < 200);
    }
    let written = r.series().unwrap().0.file_id;
    for file_id in [0, 1].map(|k| r.sealed()[k].file_id) {
        change(&r.fs, file_id, Shape::Middle);
        ask(&r);
        r.run();
        once(&mut r);
    }
    assert_eq!(r.series().unwrap().0.file_id, written);
}

/// Q-13149: the first start's steps hold it back, begun again or not.
#[test]
fn no_series_directory_is_written_before_the_first_starts_steps_end_though_a_reread_is_asked() {
    for after in 1..reread_steps() {
        let mut r = Rig::on(small(), cfg(), 1);
        for _ in 0..after {
            once(&mut r);
        }
        let before = r.series();
        ask(&r);
        let seals = seal_more(&mut r);
        hand(&mut r, &seals);
        loop {
            once(&mut r);
            if r.dirs.as_ref().unwrap().started() {
                break;
            }
            assert_eq!(r.series(), before, "after {after} steps");
        }
        let through = r.series().unwrap().1.through;
        assert!(
            through >= seals.last().unwrap().last(),
            "after {after} steps"
        );
    }
}

#[test]
fn the_series_directory_follows_the_seals_while_a_reread_waits_to_be_tried_again() {
    let mut r = rig(small());
    let before = r.load().unwrap().root;
    r.fs.fail_reads(Some("MANIFEST"));
    ask(&r);
    once(&mut r);
    let seals = seal_more(&mut r);
    hand(&mut r, &seals);
    once(&mut r);
    assert!(!r.dirs.as_ref().unwrap().started());
    let last = seals.last().unwrap().last();
    assert!(r.series().unwrap().1.through >= last);
    assert_eq!(root_file(&r).unwrap().1, before);
}

/// Q-12706, Q-13150: a reread that backs off does not leave the log above the series directory without a bound.
#[test]
fn the_position_rule_goes_on_while_a_reread_waits_to_be_tried_again() {
    let r = rig(small());
    let mut start = r.w.as_ref().unwrap().directory_start();
    start.series_positions = 1;
    let opts = DirectoryOptions {
        hook: Some(r.hook.clone()),
        status_interval: None,
    };
    let mut d = Directories::new(Arc::new(r.fs.clone()), &dir(), STORE_ID, start, opts);
    let at = synced(&r);
    while !d.started() {
        d.run(at, Duration::ZERO, T0);
    }
    r.fs.fail_reads(Some("MANIFEST"));
    ask(&r);
    d.run(at, Duration::ZERO, T0);
    assert!(!d.started());
    let due = Position {
        sequence: d.series_due_at().unwrap(),
        ..at
    };
    let has = r.hook.series(due, T0).unwrap().through;
    *r.hook.overshoot.lock().unwrap() = due.sequence - has.sequence;
    d.run(due, Duration::ZERO, T0);
    assert!(!d.started());
    assert_eq!(r.series().unwrap().1.through, due);
}

struct Steps {
    reread: AtomicBool,
    health: Mutex<u8>,
    steps: AtomicU64,
}

impl SealHook for Steps {
    fn series(&self, _: Position, _: i64) -> Option<SeriesEntries> {
        None
    }
    fn status(&self) -> Option<StatusContent> {
        Some(StatusContent {
            health: *self.health.lock().unwrap(),
            ..StatusContent::default()
        })
    }
    fn step(&self, _: Position, _: Duration, _: bool) -> Option<Duration> {
        self.steps.fetch_add(1, Ordering::SeqCst);
        None
    }
    fn reread(&self) -> bool {
        self.reread.swap(false, Ordering::SeqCst)
    }
}

#[test]
fn status_and_the_hooks_step_go_on_during_a_reread() {
    let r = rig(small());
    let hook = Arc::new(Steps {
        reread: AtomicBool::new(false),
        health: Mutex::new(0),
        steps: AtomicU64::new(0),
    });
    let mut d = Directories::new(
        Arc::new(r.fs.clone()),
        &dir(),
        STORE_ID,
        r.w.as_ref().unwrap().directory_start(),
        DirectoryOptions {
            hook: Some(hook.clone()),
            status_interval: None,
        },
    );
    let mut now = Duration::from_secs(1_000);
    while !d.started() {
        d.run(synced(&r), now, T0);
    }
    hook.reread.store(true, Ordering::SeqCst);
    let before = hook.steps.load(Ordering::SeqCst);
    let mut runs = 0;
    loop {
        now += Duration::from_secs(1);
        runs += 1;
        *hook.health.lock().unwrap() = 1 + runs % 2;
        d.run(synced(&r), now, T0);
        if d.started() {
            break;
        }
        assert_eq!(
            hook.steps.load(Ordering::SeqCst) - before,
            u64::from(runs),
            "the hook's step at each run"
        );
        let status = read_latest(&r.fs, &dir(), Family::Status, |b| {
            StatusFile::decode(b, &STORE_ID)
        });
        assert_eq!(status.unwrap().unwrap().1.health, 1 + runs % 2);
    }
    assert!(runs > 5);
}

#[test]
fn a_shutdown_during_a_reread_writes_the_due_series_directory() {
    for steps in 1..5 {
        let mut r = rig(small());
        let before = r.load().unwrap().root;
        ask(&r);
        for _ in 0..steps {
            once(&mut r);
        }
        let seals = seal_more(&mut r);
        hand(&mut r, &seals);
        let (s, now, wall) = (synced(&r), r.clock.monotonic(), r.clock.wall());
        r.dirs.as_mut().unwrap().finish(s, now, wall);
        assert!(!r.dirs.as_ref().unwrap().started());
        let last = seals.last().unwrap().last();
        assert!(r.series().unwrap().1.through >= last, "{steps} steps");
        assert_eq!(root_file(&r).unwrap().1, before, "{steps} steps");
        r.open();
        r.settle();
        assert_as_a_new_start(&r, "the next start");
    }
}

/// Q-12456: the next start keeps only a series directory of this start's stamp.
#[test]
fn a_shutdown_during_a_reread_rewrites_the_series_directory_under_the_new_stamp() {
    let r = rig(small());
    let at = synced(&r);
    let mut start = r.w.as_ref().unwrap().directory_start();
    start.stamp = Some(ResetStamp {
        sequence: at.sequence + 1,
        nonce: 3,
    });
    start.reset_after = Some(r.series().unwrap().1.through);
    let mut d = Directories::new(
        Arc::new(r.fs.clone()),
        &dir(),
        STORE_ID,
        start,
        DirectoryOptions {
            hook: Some(r.hook.clone()),
            status_interval: None,
        },
    );
    r.fs.fail_nth(FaultOp::Rename, "derived/", 0, std::io::ErrorKind::Other);
    while !d.started() {
        d.run(at, Duration::ZERO, T0);
    }
    assert_ne!(r.series().unwrap().1.stamp.map(|s| s.nonce), Some(3));
    r.fs.fail_reads(Some("MANIFEST"));
    ask(&r);
    d.run(at, Duration::ZERO, T0);
    d.finish(at, Duration::ZERO, T0);
    assert!(!d.started());
    assert_eq!(r.series().unwrap().1.stamp.map(|s| s.nonce), Some(3));
}

/// Q-13148: `kvik verify` checks every group file, not only the one the root names.
#[test]
fn group_generations_describing_the_old_file_are_gone_after_a_reread() {
    let mut r = rig(small());
    let file_id = r.sealed()[4].file_id;
    change(&r.fs, file_id, Shape::Head);
    let stale = stale_groups(&r.fs);
    assert!(!stale.is_empty());
    r.fs.clear_ops();
    let kind = std::io::ErrorKind::PermissionDenied;
    let newest = stale.last().unwrap().display().to_string();
    r.fs.fail_nth(FaultOp::Remove, &newest, 0, kind);
    ask(&r);
    let mut wait = once(&mut r);
    while !r.dirs.as_ref().unwrap().started() {
        wait = once(&mut r);
    }
    let left = stale_groups(&r.fs);
    assert_eq!(left.len(), 1, "one removal failed");
    assert!(wait.unwrap() <= Duration::from_millis(100));
    once(&mut r);
    assert!(stale_groups(&r.fs).is_empty(), "tried again");
    let ops: Vec<_> = r.fs.ops().into_iter().filter(|o| o.ok).collect();
    let root = ops
        .iter()
        .position(|o| o.op == FaultOp::Rename && o.path.extension().is_some_and(|e| e == "root"))
        .unwrap();
    let removed = ops
        .iter()
        .position(|o| o.op == FaultOp::Remove && left.contains(&o.path));
    assert!(removed.unwrap() > root);
    assert_as_a_new_start(&r, "at the end");
}

/// The group a root on disk names is there until another root is, though it describes the old file.
#[test]
fn a_stale_group_file_is_removed_only_after_the_new_root_is_written() {
    let mut r = rig(small());
    let file_id = r.sealed()[4].file_id;
    change(&r.fs, file_id, Shape::Middle);
    let named = directory::generations(&r.fs, &dir(), Family::Group(0))[0]
        .1
        .clone();
    r.fs.clear_ops();
    ask(&r);
    r.run();
    let at = |op, ends: &str| {
        let ends = ends.to_owned();
        r.fs.ops()
            .iter()
            .position(|o| o.op == op && o.path.display().to_string().ends_with(&ends))
            .unwrap()
    };
    assert!(
        at(FaultOp::Remove, &named.display().to_string()) > at(FaultOp::Rename, ".root"),
        "{:?}",
        r.fs.ops()
    );
}

#[test]
fn no_stale_group_file_is_removed_while_the_new_root_cannot_be_written() {
    let mut r = rig(small());
    change(&r.fs, r.sealed()[4].file_id, Shape::Middle);
    let named = directory::generations(&r.fs, &dir(), Family::Group(0))[0]
        .1
        .clone();
    let stale = stale_groups(&r.fs);
    assert!(stale.contains(&named));
    let before = root_file(&r);
    let kind = std::io::ErrorKind::PermissionDenied;
    r.fs.fail_nth(FaultOp::Rename, ".root", 0, kind);
    ask(&r);
    r.run();
    assert_eq!(root_file(&r), before);
    assert_eq!(stats(&r).failed, 1);
    assert!(stale_groups(&r.fs).contains(&named), "the root names it");
    r.clock.advance(Duration::from_secs(1));
    once(&mut r);
    assert_as_a_new_start(&r, "once written");
}

#[test]
fn a_full_group_held_by_an_older_generation_is_kept() {
    let r = rig(large());
    // A newer generation that lists one segment fewer.
    let gens = directory::generations(&r.fs, &dir(), Family::Group(0));
    let (f, (mut g, _)) = Group::decode(&r.fs.read(&gens[0].1).unwrap(), &STORE_ID).unwrap();
    g.segments.pop();
    let f = Frame {
        file_id: f.file_id + 1,
        ..f
    };
    let bytes = g.encode(f, STORE_ID).unwrap();
    directory::write_file(&r.fs, &dir(), Family::Group(0), f.file_id, &bytes).unwrap();
    for again in [false, true] {
        let mut r = Rig::on(r.fs.snapshot(), cfg(), 1);
        if again {
            r.run();
            ask(&r);
        }
        // The mark passes the segments only once the steps have ended, so the group is listed at one go.
        while !r.dirs.as_ref().unwrap().started() || r.hook.reread.load(Ordering::SeqCst) {
            let (now, wall) = (r.clock.monotonic(), r.clock.wall());
            let none = Position::default();
            r.dirs.as_mut().unwrap().run(none, now, wall);
        }
        once(&mut r);
        let gens = directory::generations(&r.fs, &dir(), Family::Group(0));
        assert_eq!(gens.len(), 1, "again {again}");
        assert_eq!(stats(&r).described, 0);
        assert_as_a_new_start(&r, &format!("again {again}"));
    }
}

#[test]
fn the_unlisted_count_is_not_added_to_by_a_reread() {
    let mut r = rig(small());
    let last = r.sealed().last().unwrap().clone();
    let path = sealed_path(last.file_id);
    r.fs.poke(&path, last.len as usize - 16, &[0; 16]);
    for _ in 0..3 {
        ask(&r);
        r.run();
        assert_eq!(stats(&r).unlisted, 1);
    }
}

#[derive(Clone, Debug)]
enum Act {
    Change(usize, Shape),
    Ask,
    Run(usize),
    Seal,
}

fn acts() -> impl Strategy<Value = Vec<Act>> {
    let act = prop_oneof![
        3 => (0..12usize, prop::sample::select(SHAPES.to_vec())).prop_map(|(k, s)| Act::Change(k, s)),
        3 => Just(Act::Ask),
        4 => (1..12usize).prop_map(Act::Run),
        1 => Just(Act::Seal),
    ];
    prop::collection::vec(act, 1..14)
}

#[test]
fn rereads_asked_at_any_time_end_as_a_new_start_does() {
    proptest!(config(4), |(first in any::<bool>(), acts in acts())| {
        let mut r = if first { Rig::on(small(), cfg(), 1) } else { rig(small()) };
        let segments = r.sealed();
        let mut changed = std::collections::BTreeMap::new();
        for a in &acts {
            match a {
                Act::Change(k, shape) => {
                    let id = segments[*k].file_id;
                    if let std::collections::btree_map::Entry::Vacant(e) = changed.entry(id) {
                        e.insert(*shape);
                        change(&r.fs, id, *shape);
                    }
                }
                Act::Ask => ask(&r),
                Act::Run(n) => for _ in 0..*n {
                    once(&mut r);
                    lists_only_what_is_there(&r, "between steps");
                },
                Act::Seal => {
                    let seals = seal_more(&mut r);
                    hand(&mut r, &seals);
                }
            }
        }
        ask(&r);
        r.run();
        once(&mut r);
        assert_as_a_new_start(&r, "at the end");
        let kept = changed.values().filter(|s| **s != Shape::Gone).count() as u64;
        prop_assert!(stats(&r).described <= kept);
        prop_assert_eq!(stats(&r).failed, 0);
    });
}
