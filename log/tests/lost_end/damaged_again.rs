//! Damage to a log that holds a loss an earlier start recorded, and to one a reader has judged before.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use kvik_log::writer::StartReport;

use super::*;

fn certain_positions(report: &StartReport) -> BTreeSet<u64> {
    let losses = report.losses.iter().filter(|l| certain(l));
    losses
        .flat_map(|l| l.first.unwrap()..=l.last.unwrap())
        .collect()
}

/// [`three_batches`], positions 1 to 3 left in segment 1 and 4 to 9 recorded lost by a start; the mark has left it.
fn recorded(new_boot: bool, sealed: bool) -> Rig {
    let (mut r, _, p, b) = three_batches();
    r.cut(&p, b[1].offset);
    r.boot += u8::from(new_boot);
    let report = r.open();
    assert_eq!(certain_positions(&report), (4..=9).collect());
    if sealed {
        r.seal();
    }
    r.write_facts(2);
    r.assert_no_fault();
    r.w = None;
    assert!(r.mark().file_id > 1);
    assert_eq!(r.segment(1).0.sealed, sealed);
    assert_eq!(new_reader(&mut r).named(), BTreeSet::new());
    r
}

#[test]
fn a_batch_before_a_recorded_loss_is_lost_when_its_segment_then_reads_nothing() {
    for (new_boot, sealed) in [(false, false), (true, false), (false, true), (true, true)] {
        for emptied in [false, true] {
            let case = format!("new boot {new_boot}, sealed {sealed}, emptied {emptied}");
            let mut r = recorded(new_boot, sealed);
            let fill = if emptied { Fill::Cut } else { Fill::Ones };
            damage(&r, 1, (0, u64::MAX), fill);
            let seen = new_reader(&mut r);
            assert_eq!(
                (&seen.lost, &seen.holes),
                (&vec![(1, 3)], &vec![]),
                "{case}"
            );
            assert_eq!((seen.spans.len(), seen.spans[0].0), (1, 1), "{case}");
            let kept = seen.read.clone();
            assert_eq!(
                look_up(&mut r.reader(), &[]),
                (kept.clone(), false),
                "{case}"
            );
            let taken = look_up(&mut r.reader(), &seen.spans);
            assert_eq!(taken, (kept.clone(), true), "{case}");
            r.kill();
            let mut then = certain_positions(&r.open());
            let after = new_reader(&mut r);
            then.extend(after.named());
            then.retain(|p| !(4..=9).contains(p));
            assert_eq!((then, after.read), ((1..=3).collect(), kept), "{case}");
        }
    }
}

/// Fails every open of one path while `fail` is set, around a [`MemFs`].
#[derive(Debug)]
struct Failing {
    inner: MemFs,
    path: PathBuf,
    fail: Arc<AtomicBool>,
}

impl Fs for Failing {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        if self.fail.load(Ordering::SeqCst) && path == self.path {
            return Err(std::io::Error::other("injected device error"));
        }
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<Space> {
        self.inner.space(path)
    }
}

/// A reader that cannot open the manifest while the flag is set.
fn failing(r: &Rig) -> (LogReader, Arc<AtomicBool>) {
    let fail = Arc::new(AtomicBool::new(false));
    let fs = Failing {
        inner: r.fs.clone(),
        path: dir().join("MANIFEST"),
        fail: Arc::clone(&fail),
    };
    let reader = LogReader::open(ReaderConfig::new(
        dir(),
        Arc::new(fs),
        r.clock.clone(),
        Some([r.boot; 16]),
        [99; 16],
    ))
    .unwrap();
    (reader, fail)
}

#[test]
fn a_lookup_judges_a_kept_end_again_after_a_judgement_of_it_failed() {
    let mut r = awaiting();
    r.pass_seal_interval();
    r.write_facts(1);
    assert_eq!(r.mark().file_id, 3);
    r.fs.remove_file(&r.segment(2).1).unwrap();
    let (mut reader, fail) = failing(&r);
    let kept = without(&r.acked, (10, 11));
    assert_eq!(look_up(&mut reader, &[]), (kept.clone(), false));
    fail.store(true, Ordering::SeqCst);
    let during = reader.lookup(&every(), &|_, _, _| false);
    assert!(during.is_err() || during.is_ok_and(|l| l.complete.iter().all(|c| !c)));
    fail.store(false, Ordering::SeqCst);
    assert_eq!(look_up(&mut reader, &[]), (kept, false));
}

/// The reader names positions 6 to 9 while segment 1 is the mark's, up to the mark's offset; what follows it in the file
/// held none.
#[test]
fn a_lookup_asks_for_nothing_more_at_an_end_lost_up_to_the_mark_when_its_file_is_longer_than_the_mark()
 {
    for fill in FILLS {
        let mut r = Rig::new();
        r.open();
        for n in [3, 2, 4] {
            r.write_facts(n);
        }
        let last = layout(&r, 1).pop().unwrap();
        assert_eq!(r.mark().offset, last.end);
        damage(&r, 1, (last.offset, last.end), fill);
        let mut live = r.reader();
        let mut seen = Seen::default();
        seen.refresh(&mut live, 9);
        assert_eq!((&seen.lost, seen.spans.len()), (&vec![GONE], 1));
        assert!(look_up(&mut live, &seen.spans).1);
        r.cut(&r.segment(1).1, last.end + 64);
        r.pass_seal_interval();
        r.write_facts(2);
        let len = r.fs.read(&r.segment(1).1).unwrap().len() as u64;
        assert!(r.mark().file_id == 2 && len > last.end);
        let named = seen.clone();
        seen.refresh(&mut live, 11);
        assert_eq!((&seen.lost, &seen.spans), (&named.lost, &named.spans));
        let left = without(&r.acked, GONE);
        assert_eq!(look_up(&mut live, &seen.spans), (left, true), "{fill:?}");
    }
}

/// Damages `places`, checks that a new reader reads or names each acknowledged position but `dead`, and gives what it
/// said. `live` looked up before the damage if it did at all; `known`: the spans it holds as lost.
fn damage_and_read(
    r: &mut Rig,
    places: &[Place],
    dead: &BTreeSet<u64>,
    live: &mut LogReader,
    known: &[Span],
) -> Seen {
    let mark = r.mark().last_sequence;
    for ((file_id, from, to), fill) in spans_of(r, places).0 {
        damage(r, file_id, (from, to), fill);
    }
    let mut seen = new_reader(r);
    seen.read.retain(|p, _| r.acked.contains_key(p));
    let named = seen.named();
    for p in r.acked.keys().filter(|p| !dead.contains(p)) {
        let read = seen.read.contains_key(p);
        assert_ne!(read, named.contains(p), "{p}: dead {dead:?} {seen:?}");
    }
    let mut parts = Seen::default();
    let mut reader = r.reader();
    while {
        let (u, more) = reader.refresh_some(1).unwrap();
        parts.take(&u.events, mark);
        more
    } {}
    assert_eq!(parts.named(), named, "in parts: dead {dead:?} {seen:?}");
    let fresh = named.difference(dead).count();
    for (reader, known) in [(&mut r.reader(), &[][..]), (live, known)] {
        let (facts, whole) = look_up(reader, &[]);
        assert!(facts == seen.read, "dead {dead:?} {seen:?}");
        assert!(!whole || fresh == 0, "whole: dead {dead:?} {seen:?}");
        let spans = [&seen.spans[..], known].concat();
        let taken = look_up(reader, &spans);
        assert!(taken == (facts, true), "dead {dead:?} {seen:?}");
    }
    let mut reader = r.reader();
    for k in 0..seen.spans.len() {
        let mut less = seen.spans.clone();
        less.remove(k);
        assert!(
            !look_up(&mut reader, &less).1,
            "{k}: dead {dead:?} {seen:?}"
        );
    }
    seen
}

proptest! {
    #[test]
    fn a_log_damaged_again_after_a_start_recorded_its_losses_names_the_same_lost_positions(
        shapes in shapes(),
        first in prop::collection::vec(place(), 1..=2),
        more in prop::collection::vec(1usize..=4, 0..=2),
        roll in any::<bool>(),
        mut second in prop::collection::vec(place(), 1..=2),
        // The lowest segment loses everything, header and all.
        lowest in prop::bool::weighted(0.3),
        zeros in any::<bool>(),
        new_boot in any::<bool>(),
    ) {
        let mut r = written(&shapes, zeros);
        let mut live = r.reader();
        let seen = damage_and_read(&mut r, &first, &BTreeSet::new(), &mut live, &[]);
        // The next start records positions that read as lost.
        let from_the_first = judged_from_the_first(&r);
        r.kill();
        r.boot += u8::from(new_boot);
        let dead = certain_positions(&r.open());
        if from_the_first {
            return Ok(());
        }
        for n in more {
            r.write_facts(n);
        }
        if roll {
            r.pass_seal_interval();
            r.write_facts(1);
        }
        r.assert_no_fault();
        r.w = None;

        if lowest {
            second.push(place_of(0, true));
        }
        let again = damage_and_read(&mut r, &second, &dead, &mut live, &seen.spans);
        let from_the_first = judged_from_the_first(&r);
        r.kill();
        r.boot += u8::from(new_boot);
        let report = r.open();
        let after = new_reader(&mut r);
        let mut then = certain_positions(&report);
        then.extend(after.named());
        if from_the_first {
            then.retain(|p| !again.read.contains_key(p));
        }
        let of_facts = |lost: BTreeSet<u64>| -> BTreeSet<u64> {
            let fresh = lost.into_iter().filter(|p| !dead.contains(p));
            fresh.filter(|p| r.acked.contains_key(p)).collect()
        };
        prop_assert_eq!(of_facts(then), of_facts(again.named()), "{:?} then {:?}", report, after);
    }
}

/// Segment 1, whose trailer is damaged, holds position 1, and position 2 is at the damaged head of segment 2: the
/// reader that kept what it read of segment 1 before the damage is asked for the same spans as a new one.
#[test]
fn a_loss_at_the_head_of_a_segment_is_one_loss_to_a_lookup_that_kept_the_segment_before_it() {
    let shapes: Vec<Shape> = vec![(vec![1], false), (vec![1], true), (vec![1], false)];
    let header = Place {
        length: Some(65),
        ..place_of(1, true)
    };
    let end = Place {
        at: u16::MAX,
        fill: Fill::Zeros,
        ..place_of(0, false)
    };
    check(&shapes, &[header, end], false, false);
    // Neither batch of segment 2 reads; its trailer does.
    let batches = Place {
        length: Some(249),
        ..header
    };
    check(&shapes, &[batches, end], false, false);
    // Segment 2 is the mark's.
    let shapes: Vec<Shape> = vec![(vec![1], true), (vec![1], false)];
    check(&shapes, &[header, end], false, false);
}

#[test]
fn a_lookup_that_cannot_judge_a_loss_at_the_head_of_a_segment_is_incomplete() {
    let r = written(
        &[(vec![1], false), (vec![1], true), (vec![1], false)],
        false,
    );
    let (mut reader, fail) = failing(&r);
    let every_lost = |_, _, _| true;
    let mut whole = || {
        let found = reader.lookup(&every(), &every_lost).unwrap();
        found.complete.iter().all(|&c| c)
    };
    assert!(whole());
    let end = layout(&r, 1).pop().unwrap().end;
    damage(&r, 1, (end, u64::MAX), Fill::Zeros);
    damage(&r, 2, (0, HEADER + 1), Fill::Ones);
    fail.store(true, Ordering::SeqCst);
    assert!(!whole());
    fail.store(false, Ordering::SeqCst);
    assert!(whole());
}

/// The middle one keeps its trailer.
#[test]
fn a_lookup_is_complete_with_the_spans_a_pass_named_over_three_segments_that_read_nothing() {
    let shapes: Vec<Shape> = vec![
        (vec![1], false),
        (vec![1], false),
        (vec![1], true),
        (vec![1], false),
    ];
    let header = Place {
        length: Some(249),
        ..place_of(1, true)
    };
    let places = [header, place_of(0, true), place_of(2, true)];
    check(&shapes, &places, false, false);
}

/// Segment 1 lost its seal and no position, segment 2 is whole.
#[test]
fn a_segment_that_reads_nothing_after_a_whole_one_is_lost_at_its_own_end_whatever_lies_before_them()
{
    let shapes: Vec<Shape> = vec![(vec![1], true); 4];
    let seal = Place {
        at: u16::MAX,
        fill: Fill::Zeros,
        ..place_of(0, false)
    };
    check(&shapes, &[seal, place_of(2, true)], false, false);
}
