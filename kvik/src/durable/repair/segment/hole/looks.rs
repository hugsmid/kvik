//! What one look may not conclude, and the hole beside damage that another examination has.

use super::super::property::settle;
use super::*;
use crate::durable::repair::copy::{CopyAnswer, CopyOracle};
use crate::durable::repair::segment::hole::HoleLoss;
use crate::durable::repair::segment::loss::{LossOutcome, LostSpan, Marked, Recorder};
use kvik_files::desc::FileRef;

/// The segments' examination records what the listed one is described with, and nothing of the gone one.
#[test]
fn a_gone_unlisted_segment_above_a_listed_damaged_tail_is_recorded_lost() {
    for seeded in [true, false] {
        let b = base("listed-below", Kept::Unlisted);
        b.list(3);
        let ((p, damaged), (g, gone)) = (b.segments[2], b.segments[3]);
        b.fs.poke(&b.path(p), HEADER_LEN + 20, &[0xff; 4]);
        b.remove(g);
        let mut d = b.start(false);
        settle(&mut d, seeded);
        let of = |l: &LostRange| (l.file_id, (l.first.1, l.last.1));
        let recorded: Vec<_> = b.records().iter().map(of).collect();
        assert_eq!(recorded, [(p, damaged), (g, gone)], "seeded {seeded}");
        assert!(d.latch.holes().is_empty());
    }
}

#[test]
fn a_gone_segment_above_an_unlisted_damaged_tail_is_recorded_once() {
    for seeded in [true, false] {
        let b = base("unlisted-below", Kept::Unlisted);
        let ((p, damaged), (g, gone)) = (b.segments[2], b.segments[3]);
        b.fs.poke(&b.path(p), HEADER_LEN + 20, &[0xff; 4]);
        b.remove(g);
        let mut d = b.start(false);
        settle(&mut d, seeded);
        let lost = b.lost();
        let count: u64 = lost.iter().map(|(a, z)| z - a + 1).sum();
        assert_eq!(
            minus(vec![(damaged.0, gone.1)], &lost),
            [],
            "seeded {seeded}"
        );
        assert_eq!(count, gone.1 - damaged.0 + 1, "{lost:?}");
        assert!(d.latch.holes().is_empty());
    }
}

/// The hole that segment `i` of `b` leaves.
fn hole(b: &Base, i: usize) -> Hole {
    let (f, (first, last)) = b.segments[i];
    Hole {
        generation: 0,
        first,
        last,
        next: f + 1,
    }
}

#[test]
fn a_look_that_fails_between_two_that_agree_begins_them_again() {
    for kept in EACH {
        let b = base("between", kept);
        let (f, lost) = b.segments[2];
        b.zero(f);
        let mut d = b.start(false);
        d.read(false);
        d.run();
        let name = d.b.path(f);
        d.b.fs
            .fail_opens(Some(name.file_name().unwrap().to_str().unwrap()));
        d.wait(10);
        d.b.fs.fail_opens(None);
        d.wait(600);
        d.assert_no_loss();
        d.wait(10);
        assert_eq!(d.b.lost(), [lost], "{kept:?}");
    }
}

#[test]
fn a_segment_whose_copy_is_being_written_is_never_a_loss() {
    let b = base("swapping", Kept::Unlisted);
    let (f, lost) = b.segments[2];
    b.remove(f);
    let copy = crate::durable::side_names::copy_tmp(&b.path(f));
    drop(b.fs.open(&copy, OpenMode::CreateNew).unwrap());
    let mut d = b.start(false);
    d.read(false);
    for _ in 0..5 {
        d.run();
        d.wait(600);
    }
    d.assert_no_loss();
    b.fs.remove_file(&copy).unwrap();
    d.wait(600);
    d.wait(10);
    assert_eq!(b.lost(), [lost]);
}

/// Segment `i` of `b` under the name of one not sealed.
fn unseal(b: &Base, i: usize) {
    let sealed = b.path(b.segments[i].0);
    let name = SegmentName::parse(sealed.file_name().unwrap().to_str().unwrap()).unwrap();
    let open = SegmentName {
        sealed: false,
        ..name
    };
    let to = sealed.with_file_name(open.to_string());
    b.fs.rename(&sealed, &to).unwrap();
}

/// Its id is listed under a later generation's name only, so that the listing shows nothing of this one.
#[test]
fn an_unsealed_file_that_the_listing_does_not_show_is_not_gone() {
    let b = base("not-shown", Kept::Unlisted);
    let later = SegmentName {
        generation: 1,
        file_id: b.segments[2].0,
        sealed: true,
    };
    unseal(&b, 2);
    let later = b.dir.join(LOG_DIR).join(later.to_string());
    drop(b.fs.open(&later, OpenMode::CreateNew).unwrap());
    let mut d = b.start(false);
    d.latch.note_hole(hole(&b, 2));
    for _ in 0..5 {
        d.run();
        d.wait(600);
    }
    d.assert_no_loss();
}

#[test]
fn positions_missing_in_an_unsealed_file_are_no_loss() {
    let b = base("unsealed", Kept::Unlisted);
    b.zero(b.segments[2].0);
    unseal(&b, 2);
    let mut d = b.start(false);
    d.latch.note_hole(hole(&b, 2));
    for _ in 0..5 {
        d.run();
        d.wait(600);
    }
    d.assert_no_loss();
}

/// With no copy in a bucket: a released segment stays listed on hot.
#[test]
fn positions_released_without_a_copy_are_not_recorded_lost_when_a_compacted_file_is_damaged() {
    for seeded in [true, false] {
        let b = base("released", Kept::Compacted);
        let compacted: Vec<u64> = {
            let slot = b.slot();
            let d = slot.wait().unwrap();
            let live = d.appender().catalogue().live().map(|e| &e.description);
            let files = live.filter(|d| d.kind == kind::COMPACTED);
            files.map(|d| d.file_id).collect()
        };
        b.release(3);
        b.segments[..3].iter().for_each(|(f, _)| drop(b.remove(*f)));
        let mut d = b.start(false);
        for f in compacted {
            assert!(d.latch.mark_known((0, f), "damaged".into()));
        }
        d.latch.note_hole(hole(&b, 2));
        settle(&mut d, seeded);
        assert_eq!(b.lost(), [], "seeded {seeded}");
        assert_eq!(b.quarantines(), 0, "seeded {seeded}");
        assert!(d.latch.holes().is_empty());
    }
}

/// No build moves one there yet, and its file leaves the device when one does.
#[test]
fn the_positions_of_a_segment_on_the_cold_tier_are_not_recorded_lost() {
    use kvik_files::residence::{RESIDES_COLD, Residence};
    for cold in [true, false] {
        let b = base("cold", Kept::Listed);
        let f = b.segments[2].0;
        {
            let slot = b.slot();
            let mut d = slot.wait().unwrap();
            let live = d.appender().catalogue().live().map(|e| &e.description);
            let moved = Residence {
                segments: live.filter(|d| d.file_id == f).cloned().collect(),
                residence: RESIDES_COLD,
            };
            if cold {
                d.append(moved.to_body(), 20).unwrap();
            }
        }
        b.remove(f);
        let mut d = b.start(false);
        d.latch.note_hole(hole(&b, 2));
        settle(&mut d, false);
        let want = if cold { vec![] } else { vec![b.segments[2].1] };
        assert_eq!(b.lost(), want);
        assert!(d.latch.holes().is_empty());
    }
}

/// Those of the middle become known between the second look and the record.
#[test]
fn a_hole_known_in_its_middle_when_it_is_recorded_is_recorded_beside_that() {
    let b = base("middle", Kept::Unlisted);
    let [below, middle, above] = [2, 3, 4].map(|i| b.segments[i].1);
    b.lose(b.segments[3].0, middle);
    let span = LostSpan {
        first: below.0,
        last: above.1,
        start: 0,
        end: 0,
        cause: kvik_log::manifest::LossCause::Corruption,
        time_before: None,
        time_after: None,
    };
    let loss = HoleLoss {
        generation: 0,
        file_id: b.segments[4].0,
        listed: None,
        spans: &[span],
    };
    let slot = b.slot();
    let mut d = slot.wait().unwrap();
    let told = std::cell::RefCell::new(Vec::new());
    let found = |s: &LostSpan| told.borrow_mut().push((s.first, s.last));
    let out = d.record_hole_loss(
        &loss,
        &NoCopy,
        Marked::new(),
        Recorder::default(),
        20,
        &found,
    );
    assert_eq!(out.unwrap(), LossOutcome::Recorded(2));
    assert_eq!(b.lost(), [middle, below, above]);
    assert_eq!(told.into_inner(), [below, above]);
}

struct NoCopy;

impl CopyOracle for NoCopy {
    fn answer(&self, _: FileRef, _: i64) -> CopyAnswer {
        CopyAnswer::NoCopy
    }
}

/// Found damaged before its release or between it and the removal of its file.
#[test]
fn a_released_segment_is_not_checked_named_or_quarantined() {
    use crate::durable::scrub::Source;
    let b = base("released-damaged", Kept::Compacted);
    let (found, later) = (b.segments[0].0, b.segments[1].0);
    let quarantine = |f: u64| {
        let slot = b.slot();
        let mut d = slot.wait().unwrap();
        let of = kvik_files::desc::FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: f,
        };
        let hash = d.appender().catalogue().file(of).unwrap().description.hash;
        d.quarantine_segment(f, hash, 20).unwrap().is_some()
    };
    let named = || {
        let slot = b.slot();
        let d = slot.wait().unwrap();
        let c = d.appender().catalogue();
        let found = crate::durable::manifest::segment_loss::findings(c);
        found.map(|e| e.description.file_id).collect::<Vec<_>>()
    };
    let checked = || {
        let mut source = SlotSource::default();
        assert!(source.0.set(b.slot()).is_ok());
        let live = source.live().unwrap();
        let segments = live.iter().filter(|i| i.key.kind == kind::LOG_SEGMENT);
        segments.map(|i| i.key.file_id).collect::<Vec<_>>()
    };
    assert!(quarantine(found));
    assert_eq!(named(), [found]);
    assert!(checked().contains(&later));
    b.release(3);
    assert_eq!(named(), []);
    assert!(!quarantine(later));
    let released: Vec<u64> = b.segments[..3].iter().map(|s| s.0).collect();
    assert!(checked().iter().all(|f| !released.contains(f)));
    assert!(!checked().is_empty());
}
