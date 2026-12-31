//! What one look may not conclude, and the hole beside damage that another examination has.

use super::super::property::settle;
use super::*;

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
        let compacted: Vec<_> = {
            let slot = b.slot();
            let mut d = slot.wait().unwrap();
            let of = |k| {
                let live = d.appender().catalogue().live().map(|e| &e.description);
                live.filter(|d| d.kind == k).cloned().collect::<Vec<_>>()
            };
            let (mut segments, files) = (of(kind::LOG_SEGMENT), of(kind::COMPACTED));
            segments.retain(|s| b.segments[..3].iter().any(|(f, _)| *f == s.file_id));
            assert_eq!(segments.len(), 3);
            let record = kvik_files::residence::Residence {
                segments,
                residence: kvik_files::residence::RELEASED_NO_COPY,
            };
            d.append(record.to_body(), 10).unwrap();
            files.iter().map(FileDescription::file_ref).collect()
        };
        b.segments[..3].iter().for_each(|(f, _)| drop(b.remove(*f)));
        let mut d = b.start(false);
        for f in compacted {
            assert!(d.latch.mark_known((0, f.file_id), "damaged".into()));
        }
        d.latch.note_hole(hole(&b, 2));
        settle(&mut d, seeded);
        assert_eq!(b.lost(), [], "seeded {seeded}");
        assert_eq!(b.quarantines(), 0, "seeded {seeded}");
        assert!(d.latch.holes().is_empty());
    }
}
