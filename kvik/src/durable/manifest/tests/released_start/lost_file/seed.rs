//! The series directory written after a file is recorded lost while the store runs, and who starts from it (`format.md`
//! A.18, Q-13718).

use super::windows::{WEEK, all_taken, files_of, open, put, reader, sealed_of, width};
use super::*;
use crate::durable::read::latest;
use crate::durable::reader::DurableReader;
use crate::read::Live;
use kvik_log::directory::series::SeriesDirectory;
use kvik_log::directory::{self, Family};
use kvik_log::writer::{lost_below, lost_entries};

mod append;
mod left;
mod memory;
mod process;
mod unread;

const ONE: &str = "a/b/one";
const TWO: &str = "a/b/two";

/// Series one has its newest facts in the file of the third week, series two in the file of the first, whose positions
/// lie inside the other's; the log keeps older facts of series two.
const NESTED: [[(usize, i64); 3]; 3] = [
    [(0, 2 * WEEK), (1, 11), (1, 12)],
    [(1, 13), (0, 2 * WEEK + 1), (1, 1)],
    [(1, 2), (1, 3), (1, 4)],
];

/// The rig of a store on `fs`, a copy of `r`'s.
fn on(r: &Rig, fs: MemFs) -> Rig {
    Rig {
        config: super::super::config_on(&fs, &r.clock, &r.dir, true),
        fs,
        clock: r.clock.clone(),
        dir: r.dir.clone(),
    }
}

/// The live files, the one with the widest range first: that of the third week, then that of the first, then the
/// definitions'.
fn widest_first(w: &Writer) -> Vec<FileDescription> {
    let mut v = live_compacted(w);
    v.sort_by_key(|f| std::cmp::Reverse(width(f)));
    assert!(v.len() > 1);
    v
}

/// Damages the rows of `f` and leaves its index whole.
fn damage_rows(r: &Rig, w: &Writer, f: &FileDescription) {
    let path = final_path(&r.dir, f.generation, f.file_id);
    let id = kvik_chunk::file::Identity {
        store_id: w.store_id,
        generation: f.generation,
        file_id: f.file_id,
    };
    let file = kvik_chunk::file::CompactedFile::open(r.fs.read(&path).unwrap(), &id, None).unwrap();
    let at = file.index().unwrap()[0].chunk_offset;
    r.fs.poke(&path, usize::try_from(at).unwrap() + 40, b"XXXXXXXX");
}

fn lose(r: &Rig, w: &Writer, f: &FileDescription) {
    damage_rows(r, w, f);
    w.record_file_lost(call(f)).unwrap();
}

/// The `t` of the live value of `id`.
fn live(r: &Arc<DurableReader>, id: SeriesId, now: i64) -> Option<i64> {
    let live = r
        .with_latest(|v| latest::live(r, v, id, now))
        .unwrap_or_else(|e| panic!("live of {id:?}: {e}"));
    match live {
        Live::Value(v) => Some(v.fact.t.0),
        l => {
            assert!(matches!(l, Live::None), "{l:?}");
            None
        }
    }
}

/// What a reader opened now, as in another process, answers; whether it continued a series directory.
fn new_reader(r: &Rig, ids: &[SeriesId]) -> (Vec<Option<i64>>, bool) {
    let next = reader(r);
    let now = r.clock.wall().0;
    let all = ids.iter().map(|&id| live(&next, id, now)).collect();
    (all, next.seeded())
}

/// The newest series directory a start or a reader would take on what the manifest records lost.
fn taken(r: &Rig, store_id: &[u8; 16]) -> Option<SeriesDirectory> {
    if directory::series_voided(&r.fs, &r.dir) {
        return None;
    }
    let m = read_manifest(&manifest_bytes(&r.fs, &r.dir), store_id).unwrap();
    let lost = lost_entries(m.lost_ranges());
    let valid = |b: &[u8]| {
        let (f, d) = SeriesDirectory::decode(b, store_id)?;
        if lost_below(&lost, d.through) <= d.lost {
            Ok((f, d))
        } else {
            Err(directory::DerivedError::Invalid("behind a loss"))
        }
    };
    directory::read_latest(&r.fs, &r.dir, Family::Series, valid)
        .unwrap()
        .map(|(_, d)| d)
}

/// Whether the directory a start or a reader would take reaches the last synced position.
fn is_whole(r: &Rig, w: &Writer) -> bool {
    let synced = w.log().as_ref().unwrap().sync_mark().unwrap();
    taken(r, &w.store_id).is_some_and(|d| d.through == synced)
}

/// Waits for a directory of every fact: an earlier one, of some of them, may be valid until the next falls due.
fn directory_written(r: &Rig, w: &Writer) {
    until("a series directory", || {
        r.clock.advance(Duration::from_secs(10));
        is_whole(r, w)
    });
}

fn candidate(d: &SeriesDirectory, id: SeriesId) -> Option<i64> {
    let e = d.entries.iter().find(|e| e.series_id == id.0);
    e.expect("every series keeps an entry")
        .candidate
        .map(|c| c.t)
}

#[test]
fn live_of_a_series_whose_newest_value_was_in_a_lost_file_is_the_newest_left() {
    // What is left is in the log, or in the other file only.
    let in_the_log = [
        [(0, 2 * WEEK), (0, 1), (0, 2)],
        [(0, 3), (0, 2 * WEEK + 1), (0, 4)],
        [(0, 5), (0, 6), (0, 7)],
    ];
    let in_a_file = [
        [(0, 2 * WEEK), (0, 11), (0, 12)],
        [(0, 13), (0, 2 * WEEK + 1), (0, 1)],
        [(0, 2), (0, 3), (0, 4)],
    ];
    for (what, facts, left) in [("log", in_the_log, 7), ("file", in_a_file, 13)] {
        let (r, w, ids, _) = files_of(&format!("seed-left-{what}"), true, &[ONE], &facts);
        directory_written(&r, &w);
        assert_eq!(new_reader(&r, &ids), (vec![Some(2 * WEEK + 1)], true));
        lose(&r, &w, &widest_first(&w)[0]);
        directory_written(&r, &w);
        assert_eq!(new_reader(&r, &ids), (vec![Some(left)], true), "{what}");
        assert_eq!(
            live(&w.reader().unwrap(), ids[0], r.clock.wall().0),
            Some(left)
        );
        let d = taken(&r, &w.store_id).unwrap();
        assert_eq!(candidate(&d, ids[0]), None, "{what}");
        assert!(d.entries[0].candidate_unsure && d.entries[0].counts.is_none());
        w.shutdown().unwrap();
    }
}

/// The log still holds the facts, so the call is refused and the directories keep them.
#[test]
fn a_loss_refused_over_a_kept_prefix_leaves_the_directories_as_they_were() {
    let (r, w, ids, _) = files_of("seed-kept", false, &[ONE, TWO], &NESTED);
    directory_written(&r, &w);
    let before = taken(&r, &w.store_id).unwrap();
    let f = widest_first(&w).remove(0);
    damage(&r, &f);
    let refused = w.record_file_lost(call(&f));
    assert!(
        matches!(
            refused,
            Err(RecordLostError::Refused(LostRefusal::LogHolds { .. }))
        ),
        "{refused:?}"
    );
    let after = taken(&r, &w.store_id).unwrap();
    assert_eq!(after, before);
    assert_eq!(
        [ids[0], ids[1]].map(|id| candidate(&after, id)),
        [Some(2 * WEEK + 1), Some(13)]
    );
    w.shutdown().unwrap();
}

/// Q-13846: the second loss lies inside positions already lost, so no count tells a directory that still names its
/// file's facts from one that does not. Every kill of the second call leaves none in use beside the record.
#[test]
fn a_second_file_lost_under_the_same_positions_leaves_no_directory_with_its_entries() {
    let (r, w, ids, _) = files_of("seed-nested", true, &[ONE, TWO], &NESTED);
    let id = w.store_id;
    let files = widest_first(&w);
    lose(&r, &w, &files[0]);
    directory_written(&r, &w);
    assert_eq!(new_reader(&r, &ids), (vec![None, Some(13)], true));
    assert_eq!(candidate(&taken(&r, &id).unwrap(), ids[1]), Some(13));
    damage_rows(&r, &w, &files[1]);
    w.shutdown().unwrap();
    drop(w);
    // Makes the next segment, so that a kill falls in the call. The start folds the kept log alone (Q-13299) and leaves
    // the last run's directory in force.
    open(&r).shutdown().unwrap();
    assert_eq!(candidate(&taken(&r, &id).unwrap(), ids[1]), Some(13));
    let clean = r.fs.snapshot();
    let (mut marked, mut recorded) = (0, 0);
    // Whether the call ended before the crash that `plan` makes.
    let mut killed = |what: &str, plan: &dyn Fn(&MemFs)| {
        let run = on(&r, clean.snapshot());
        let w = open(&run);
        plan(&run.fs);
        let _ = w.record_file_lost(call(&files[1]));
        drop(w);
        let ended = !run.fs.crashed();
        run.fs.set_sync_hook(None);
        run.fs.restart();
        let m = read_manifest(&manifest_bytes(&run.fs, &run.dir), &id).unwrap();
        let lost = m.lost_ranges().count() == 2;
        marked += usize::from(!lost && directory::series_voided(&run.fs, &run.dir));
        recorded += usize::from(lost);
        if let Some(d) = taken(&run, &id) {
            assert!(!lost || candidate(&d, ids[1]) != Some(13), "{what}");
        }
        // Not recorded lost, the damaged file fails the read.
        if lost {
            assert_eq!(new_reader(&run, &ids).0, [None, Some(4)], "{what}");
        }
        ended
    };
    let mut quiet = 0;
    for n in 0..1_024 {
        if quiet == QUIET {
            break;
        }
        let ended = killed(&format!("{n}"), &|fs| fs.crash_after(n));
        quiet = if ended { quiet + 1 } else { 0 };
    }
    // The writer's threads move the points above by timing, and may move them all past the few between the marker and
    // the record: these count from the marker's own sync.
    for n in 0..8 {
        killed(&format!("marker and {n}"), &|fs| {
            let (at, once) = (fs.clone(), std::sync::Once::new());
            fs.set_sync_hook(Some(Arc::new(move |p| {
                if p.ends_with("series.void") {
                    once.call_once(|| at.crash_after(n));
                }
            })));
        });
    }
    assert!(marked > 0 && recorded > 0, "{marked}, {recorded}");
}

#[test]
fn a_file_lost_after_another_in_the_same_run_under_its_positions_is_judged_too() {
    let (r, w, ids, _) = files_of("seed-nested-run", true, &[ONE, TWO], &NESTED);
    let files = widest_first(&w);
    lose(&r, &w, &files[0]);
    directory_written(&r, &w);
    let before = taken(&r, &w.store_id).unwrap();
    lose(&r, &w, &files[1]);
    directory_written(&r, &w);
    assert_eq!(new_reader(&r, &ids), (vec![None, Some(4)], true));
    let after = taken(&r, &w.store_id).unwrap();
    assert_eq!((after.through, after.lost), (before.through, before.lost));
    assert_eq!(candidate(&after, ids[1]), None);
    assert!(
        !directory::series_voided(&r.fs, &r.dir),
        "the marker is gone"
    );
    w.shutdown().unwrap();
}

/// The loss is on record and the file is not retired: its series are judged all the same, and the second call, which
/// only retires, changes nothing.
#[test]
fn a_failed_retire_leaves_the_entries_judged() {
    let mut failed = 0;
    for skip in 0..8 {
        let name = format!("seed-retire-{skip}");
        let (r, w, ids, _) = files_of(&name, true, &[ONE, TWO], &NESTED);
        directory_written(&r, &w);
        let f = widest_first(&w).remove(0);
        damage_rows(&r, &w, &f);
        let kind = std::io::ErrorKind::Other;
        r.fs.fail_nth(FaultOp::Sync, "MANIFEST", skip, kind);
        let called = w.record_file_lost(call(&f));
        if lost_and_retired(&w, &f) != (true, false) {
            continue;
        }
        assert!(called.is_err());
        failed += 1;
        directory_written(&r, &w);
        let d = taken(&r, &w.store_id).unwrap();
        assert_eq!(
            (candidate(&d, ids[0]), candidate(&d, ids[1])),
            (None, Some(13))
        );
        assert!(d.lost > 0);
        assert_eq!(new_reader(&r, &ids), (vec![None, Some(13)], true));
    }
    assert!(failed > 0);
}

#[test]
fn an_idle_store_writes_a_directory_after_a_loss() {
    let (r, w, ids, _) = files_of("seed-idle", true, &[ONE, TWO], &NESTED);
    directory_written(&r, &w);
    let at = r.clock.wall();
    lose(&r, &w, &widest_first(&w)[0]);
    // The clock stands still: the loss wakes the thread that writes.
    until("a directory", || is_whole(&r, &w));
    assert_eq!(new_reader(&r, &ids), (vec![None, Some(13)], true));
    assert_eq!(r.clock.wall(), at);
    w.shutdown().unwrap();
}

/// The counts of the lost file's rows cannot be taken off, so its entries carry no start counts (Q-13847).
#[test]
fn the_next_start_after_a_loss_in_a_run_is_not_seeded_from_its_directory() {
    let (r, w, ids, _) = files_of("seed-next-start", true, &[ONE, TWO], &NESTED);
    directory_written(&r, &w);
    w.shutdown().unwrap();
    drop(w);
    let w = open(&r);
    assert!(w.stats().ingest.start_seeded);
    directory_written(&r, &w);
    lose(&r, &w, &widest_first(&w)[0]);
    directory_written(&r, &w);
    let counts = |d: &SeriesDirectory| -> Vec<bool> {
        d.entries.iter().map(|e| e.counts.is_some()).collect()
    };
    assert_eq!(counts(&taken(&r, &w.store_id).unwrap()), [false, true]);
    w.shutdown().unwrap();
    drop(w);
    let w = open(&r);
    assert!(!w.stats().ingest.start_seeded);
    assert_eq!(new_reader(&r, &ids).0[0], None);
    w.shutdown().unwrap();
}

/// Neither a damaged header nor a missing file says which series it held: those whose names its layout leaves out stay
/// as they are, and all are judged where it names none.
#[test]
fn a_lost_file_that_cannot_be_read_judges_every_series_its_layout_may_hold() {
    for (names, two_left) in [(Some(("a/b/note", "a/b/note")), true), (None, false)] {
        let (r, w, id) = sealed_store(&format!("seed-unread-{two_left}"), 3);
        let spec = SeriesSpec::new(TWO, Kind::Text, "");
        let two = w.define(&spec).unwrap();
        seal_one(&r, &w, two, 3);
        let gone = compact_and_release_with(&r, &w, 2, true, |l| {
            l.name_range = names.map(|(a, z)| (a.into(), z.into()));
        });
        unlink(&r, &gone);
        directory_written(&r, &w);
        let f = widest_first(&w).remove(0);
        damage(&r, &f);
        w.record_file_lost(call(&f)).unwrap();
        directory_written(&r, &w);
        let d = taken(&r, &w.store_id).unwrap();
        assert_eq!(candidate(&d, id), None);
        assert_eq!(candidate(&d, two).is_some(), two_left);
        w.shutdown().unwrap();
    }
}
