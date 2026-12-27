//! What a rebuild leaves for readers: the log directory brought up to the new file in the same run (`format.md` A.18),
//! and the same facts, losses and shown cause before the swap, across it and after a restart.

use kvik_log::directory::catalogue::{LogDirectory, load, read_trailer};
use kvik_log::directory::{DERIVED_DIR, Family, generations};
use kvik_log::writer::writer_catalogue;

use super::loss::{batches, losses};
use super::rebuild::{bytes, damage_batch, found, now, restated, sha};
use super::*;
use crate::durable::read::source::{Pass, Read, Source};
use crate::durable::reader::DurableReader;
use crate::health::{LossKind, LossReport};

/// The batch lost, by its place in the segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lost {
    Head,
    Middle,
    Tail,
}

/// A store with a sealed segment of three batches or more between two others, every one listed, shut down; made again
/// where the seal timer cut that segment short.
fn between(name: &str) -> (Rig, [u8; 16], FileDescription) {
    (0..20)
        .find_map(|_| tried(name))
        .expect("the timer cut every middle segment")
}

fn tried(name: &str) -> Option<(Rig, [u8; 16], FileDescription)> {
    let r = rig(name);
    let w = r.open(Job::ListLong);
    let id = w.store_id;
    let s = define(&w);
    for k in 0..3 {
        for t in 0..4 {
            emit(&w, s, 10 * k + t);
        }
        r.seal(&w, s, 10 * k + 4);
    }
    r.until("all listed", || r.listed(&id) == r.segments().len());
    let c = r.catalogue(&id);
    let mut all: Vec<_> = c.live().map(|e| e.description.clone()).collect();
    all.sort_by_key(|d| d.file_id);
    let d = all.swap_remove(1);
    let whole = batches(&r, id, &d).len() >= 3;
    w.shutdown().unwrap();
    whole.then_some((r, id, d))
}

/// Damages the batch at `at` of `d` and gives its positions.
fn lose(r: &Rig, w: &Writer, d: &FileDescription, at: Lost) -> (u64, u64) {
    let b = batches(r, w.store_id, d);
    let k = match at {
        Lost::Head => 0,
        Lost::Middle => 1,
        Lost::Tail => b.len() - 1,
    };
    damage_batch(r, w, d, k);
    (b[k].1, b[k].2)
}

/// A reader of another process.
fn other(r: &Rig) -> DurableReader {
    let mut env = Env::test(r.clock.clone());
    env.fs = Arc::new(r.fs.clone());
    let hour = Duration::from_secs(3_600);
    DurableReader::open(&r.dir, &env, hour, hour).unwrap()
}

/// Every fact `reader` finds, by sequence.
fn facts(reader: &DurableReader) -> BTreeMap<u64, String> {
    reader.refresh().unwrap();
    let v = reader.snapshot().unwrap();
    let all: Vec<u32> = (0..64).collect();
    let pass = Pass {
        series: &all,
        from: i64::MIN,
        to: i64::MAX,
        above: None,
        upto: v.cut().durable,
        revisions: false,
    };
    match reader.chunk_source(&v, false).read(&pass, u64::MAX / 4, 0) {
        Ok(Read::Rows(rows)) => rows
            .iter()
            .map(|s| (s.position.sequence, format!("{s:?}")))
            .collect(),
        got => panic!("{got:?}"),
    }
}

/// The lost ranges and what is shown of each.
fn shown(reader: &DurableReader) -> Vec<impl PartialEq + std::fmt::Debug + use<>> {
    let l = reader.losses().unwrap().into_iter();
    l.filter(|l| l.kind == LossKind::DataLost)
        .map(|l: LossReport| (l.identity, l.first, l.last, l.file_id, l.cause, l.recorded))
        .collect()
}

fn directory(r: &Rig, id: &[u8; 16]) -> LogDirectory {
    let c = writer_catalogue(&r.fs, &r.dir, id, 0).unwrap();
    load(&r.fs, &r.dir, id, &c).unwrap().unwrap()
}

/// The directory a start makes of the same files with none to go by.
fn new_starts(r: &Rig, id: &[u8; 16]) -> LogDirectory {
    let twin = Rig {
        fs: r.fs.snapshot(),
        clock: r.clock.clone(),
        dir: r.dir.clone(),
    };
    for e in twin.fs.read_dir(&r.dir.join(DERIVED_DIR)).unwrap() {
        let p = r.dir.join(DERIVED_DIR).join(e.name);
        twin.fs.remove_file(&p).unwrap();
    }
    let w = twin.open(Job::ListOnly);
    let n = twin.segments().len();
    let listed = || {
        let c = writer_catalogue(&twin.fs, &twin.dir, id, 0).unwrap();
        let d = load(&twin.fs, &twin.dir, id, &c).unwrap()?;
        (d.segments().count() == n).then_some(d)
    };
    twin.until("described", || listed().is_some());
    w.shutdown().unwrap();
    directory(&twin, id)
}

#[test]
fn a_rebuild_brings_the_log_directory_up_to_the_new_file_with_no_restart() {
    for at in [Lost::Head, Lost::Tail] {
        let (r, id, d) = between(&format!("rebuild-directory-{at:?}"));
        let w = r.open(Job::ListOnly);
        w.wait_scan();
        let was = directory(&r, &id);
        assert!(was.segments().any(|s| s.sha256 == d.hash));
        let (own, others) = (w.reader().unwrap(), other(&r));
        let mut want = facts(&own);
        assert_eq!(facts(&others), want);
        let (a, z) = lose(&r, &w, &d, at);
        want.retain(|s, _| !(a..=z).contains(s));
        // Finds the damage, as any query does.
        let late = other(&r);
        let _ = w.reader().unwrap().with(|_, _| Ok(()));
        r.until("rebuilt", || restated(&r, &id) == 1);
        let new = now(&r, &id, &d);
        r.until("read again", || {
            directory(&r, &id).segments().any(|s| s.sha256 == new.hash)
        });
        let got = directory(&r, &id);
        let n = got.segments().find(|s| s.file_id == d.file_id).unwrap();
        let path = segment_path(&r, &d);
        let (len, t) = read_trailer(&r.fs, &path).unwrap();
        assert_eq!(n.sha256, sha(&bytes(&r, &d)), "{at:?}");
        assert_eq!((n.len, n.file_crc32c), (len, t.file_crc32c), "{at:?}");
        assert_eq!(
            (n.first_sequence, n.last_sequence),
            (t.first_sequence, t.last_sequence),
            "{at:?}"
        );
        assert_ne!(new.range, d.range, "{at:?}: an end is cut");
        // `load` gives only a contiguous group that matches the files.
        assert!(got.groups.iter().all(Option::is_some), "{at:?}");
        assert_eq!(got.groups, new_starts(&r, &id).groups, "{at:?}");
        assert_eq!(got.root.lost.len(), 1, "{at:?}");
        for reader in [&others, &late, &other(&r)] {
            assert_eq!(facts(reader), want, "{at:?}");
        }
        w.shutdown().unwrap();
        let w = r.open(Job::ListOnly);
        assert_eq!(facts(&w.reader().unwrap()), want, "{at:?}: after a start");
        w.shutdown().unwrap();
    }
}

#[test]
fn readers_see_the_same_facts_before_and_after_the_rebuild() {
    for at in [Lost::Head, Lost::Middle, Lost::Tail] {
        let (r, id, d) = between(&format!("rebuild-readers-{at:?}"));
        let by_hand = ByHand::new();
        let w = r.open(Job::ListOnly);
        drop(by_hand);
        w.wait_scan();
        let mut want = facts(&w.reader().unwrap());
        let (a, z) = lose(&r, &w, &d, at);
        want.retain(|s, _| !(a..=z).contains(s));
        // Recorded in this run, and rebuilt in the next.
        let mut e = examine(&r, &w, &d);
        settle(&mut e, d.file_id);
        assert_eq!((losses(&r, &id, &d).len(), restated(&r, &id)), (1, 0));
        let before = other(&r);
        let (was, cause) = (facts(&before), shown(&before));
        assert_eq!(was, want, "{at:?}");
        assert_eq!(cause.len(), 1, "{at:?}");
        w.shutdown().unwrap();
        let w = r.open(Job::ListOnly);
        r.until("rebuilt", || restated(&r, &id) == 1);
        let after = other(&r);
        for (who, reader) in [
            ("open across the swap", &before),
            ("opened after", &after),
            ("the store's own", &*w.reader().unwrap()),
        ] {
            assert_eq!(facts(reader), was, "{at:?}: {who}");
            assert_eq!(shown(reader), cause, "{at:?}: {who}");
        }
        w.shutdown().unwrap();
        let w = r.open(Job::ListOnly);
        for (who, reader) in [
            ("open since before", &before),
            ("the store's own", &*w.reader().unwrap()),
        ] {
            assert_eq!(facts(reader), was, "{at:?}: {who}, after a restart");
            assert_eq!(shown(reader), cause, "{at:?}: {who}, after a restart");
        }
        w.shutdown().unwrap();
    }
}

/// Q-13071.
#[test]
fn a_loss_cut_off_a_rebuilt_segment_stays_shown_once_a_compacted_file_spans_it() {
    for at in [Lost::Head, Lost::Middle, Lost::Tail] {
        let (r, id, d) = between(&format!("rebuild-spanned-{at:?}"));
        let by_hand = ByHand::new();
        let w = r.open(Job::ListOnly);
        drop(by_hand);
        w.wait_scan();
        let (a, z) = lose(&r, &w, &d, at);
        let mut e = examine(&r, &w, &d);
        settle(&mut e, d.file_id);
        let cause = shown(&other(&r));
        assert_eq!(cause.len(), 1, "{at:?}");
        w.shutdown().unwrap();
        // Rebuilt before the job runs, so that one run takes all three segments.
        let w = r.open(Job::ListOnly);
        r.until("rebuilt", || restated(&r, &id) == 1);
        w.shutdown().unwrap();
        let w = r.open(Job::On);
        let spans = |c: &Catalogue| {
            c.live().any(|e| {
                let r = e.description.range.unwrap();
                e.description.kind == kind::COMPACTED && r.0.1 < a && z < r.1.1
            })
        };
        r.until("never compacted", || spans(&r.catalogue(&id)));
        assert_eq!(shown(&other(&r)), cause, "{at:?}: another process");
        let own = w.reader().unwrap();
        own.refresh().unwrap();
        assert_eq!(shown(&own), cause, "{at:?}: the store's own");
        let l = w.losses().into_iter();
        let n = l.filter(|l| l.kind == LossKind::DataLost).count();
        assert_eq!(n, 1, "{at:?}: the store's list");
        w.shutdown().unwrap();
    }
}

fn series_files(r: &Rig) -> usize {
    generations(&r.fs, &r.dir, Family::Series).len()
}

/// The directory read again names the loss, so a series directory written after it would count the loss and still hold
/// the facts that are gone.
#[test]
fn a_loss_recorded_while_the_store_runs_ends_its_series_directories_once_the_log_directory_names_it()
 {
    let (r, id, d) = between("rebuild-series");
    let w = r.open(Job::ListOnly);
    w.wait_scan();
    found(&w, &d);
    lose(&r, &w, &d, Lost::Tail);
    w.shutdown().unwrap();
    assert!(series_files(&r) > 0);
    let w = r.open(Job::ListOnly);
    r.until("rebuilt", || restated(&r, &id) == 1);
    r.until("removed", || series_files(&r) == 0);
    w.shutdown().unwrap();
    assert_eq!(series_files(&r), 0);
}
