//! The examination of holes over a real manifest and log, stepped by hand; and in an open store.

use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::image::read as read_image;
use kvik_files::record::Body;
use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::{FaultOp, OpenMode};
use kvik_log::header::HEADER_LEN;
use kvik_log::manifest::LostRange;
use kvik_log::name::SegmentName;
use kvik_log::reader::Wanted;
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::{LOG_DIR, MANIFEST};
use kvik_log::writer::Position as LogPos;

use super::super::Parts;
use super::super::loss::Recorder;
use super::*;
use crate::durable::manifest::{self, Slot};
use crate::durable::read::chunk_rig::ChunkRig;
use crate::durable::repair::driver::RepairDriver;
use crate::durable::scan::scan_below;
use crate::durable::scrub::SlotSource;
use crate::durable::start::{log_reader, read_origin};
use crate::env::{Env, ManualClock, MemFs};

#[path = "hole/consumer_property.rs"]
mod consumer_property;
#[path = "hole/consumers.rs"]
mod consumers;
#[path = "hole/harness.rs"]
mod harness;
#[path = "hole/listing.rs"]
pub(super) mod listing;
#[path = "hole/looks.rs"]
mod looks;
#[path = "hole/scan.rs"]
mod scan_below_seed;
#[path = "hole/store.rs"]
mod store;
#[path = "hole/unseeded_gates.rs"]
mod unseeded_gates;
#[path = "hole/whole_store_property.rs"]
mod whole_store_property;

pub(super) use harness::*;

const EACH: [Kept; 2] = [Kept::Unlisted, Kept::Listed];

#[test]
fn a_hole_is_recorded_after_two_looks_ten_seconds_apart() {
    for kept in EACH {
        let b = base("two-looks", kept);
        let (f, lost) = b.segments[2];
        b.zero(f);
        for seeded in [true, false] {
            let mut d = b.fork().start(false);
            d.read(seeded);
            d.run();
            d.assert_no_loss();
            assert_eq!(d.latch.unreadable_holes(), [f].into());
            d.wait(9);
            d.assert_no_loss();
            d.wait(1);
            assert_eq!(d.b.lost(), [lost], "{kept:?} seeded {seeded}");
            let r = &d.b.records()[0];
            let len = d.b.fs.read(&d.b.path(f)).unwrap().len() as u64;
            assert_eq!(
                (r.file_id, r.offset, r.length),
                (f, HEADER_LEN as u64, len - HEADER_LEN as u64)
            );
            d.wait(600);
            d.wait(600);
            assert!(d.latch.holes().is_empty());
            assert!(d.latch.unreadable_holes().is_empty());
            assert_eq!(d.b.lost().len(), 1, "recorded once");
            assert!(d.lookup());
        }
    }
}

#[test]
fn a_gone_unlisted_segment_is_recorded_lost_after_two_looks() {
    let b = base("gone-unlisted", Kept::Unlisted);
    let (f, lost) = b.segments[2];
    b.remove(f);
    let mut d = b.start(false);
    d.read(false);
    d.run();
    d.assert_no_loss();
    d.wait(10);
    assert_eq!(d.b.lost(), [lost]);
    let r = &d.b.records()[0];
    assert_eq!((r.file_id, r.offset, r.length), (f, 0, 0));
    assert_eq!(r.cause, kvik_log::manifest::LossCause::Corruption);
    assert!(r.time_before.is_some() && r.time_after.is_some());
    assert_eq!(d.quarantines(), 0);
    // A loss with no bytes counts as recorded.
    assert_eq!(d.latch.found().len(), 1);
    assert_eq!(d.latch.found_unrecorded(&d.b.records()), []);
}

#[test]
fn two_gone_neighbours_are_one_loss_or_one_for_each_that_is_described() {
    for kept in EACH {
        let b = base("two-gone", kept);
        let ((f, x), (g, y)) = (b.segments[2], b.segments[3]);
        b.remove(f);
        b.remove(g);
        let mut d = b.start(false);
        d.read(false);
        d.run();
        d.wait(10);
        let want = match kept {
            Kept::Unlisted => vec![(f, (x.0, y.1))],
            _ => vec![(f, x), (g, y)],
        };
        let of = |l: &LostRange| (l.file_id, (l.first.1, l.last.1));
        assert_eq!(d.b.records().iter().map(of).collect::<Vec<_>>(), want);
    }
}

#[test]
fn a_gone_listed_segment_waits_while_a_copy_may_come() {
    let b = base("gone-listed", Kept::Listed);
    let (f, _) = b.segments[2];
    b.remove(f);
    let mut d = b.start(true);
    d.read(true);
    d.run();
    assert_eq!(d.quarantines(), 0, "one look says nothing");
    assert_eq!(d.latch.unreadable_holes(), [f].into());
    d.wait(10);
    assert_eq!(d.quarantines(), 1);
    assert!(d.latch.unreadable_holes().is_empty(), "the finding speaks");
    for _ in 0..5 {
        d.wait(600);
    }
    d.assert_no_loss();
    assert_eq!(d.quarantines(), 1);
}

#[test]
fn a_file_that_returns_while_a_copy_may_come_was_never_shown_lost() {
    let b = base("returns", Kept::Listed);
    let (f, _) = b.segments[2];
    let bytes = b.remove(f);
    let mut d = b.start(true);
    d.read(true);
    d.run();
    d.wait(10);
    d.assert_no_loss();
    d.b.put(f, &bytes);
    d.wait(600);
    d.wait(600);
    d.assert_no_loss();
    assert!(d.latch.holes().is_empty());
    assert!(d.lookup());
}

#[test]
fn a_finding_on_a_gone_file_reaches_its_record_after_a_restart() {
    let b = base("finding", Kept::Listed);
    let (f, lost) = b.segments[2];
    b.remove(f);
    let mut d = b.start(true);
    d.read(true);
    d.run();
    d.wait(10);
    assert_eq!((d.quarantines(), d.b.lost()), (1, vec![]));
    let b = d.b.fork();
    // No reader meets the hole, and no copy may come.
    let mut d = b.start(false);
    d.run();
    d.assert_no_loss();
    d.wait(10);
    assert_eq!(d.b.lost(), [lost]);
    assert_eq!(d.quarantines(), 1);
}

#[test]
fn a_hole_served_by_compacted_files_is_never_a_loss() {
    let b = base("served", Kept::Compacted);
    for harm in [Base::zero, |b: &Base, f| drop(b.remove(f))] {
        let b = b.fork();
        let (f, (first, last)) = b.segments[1];
        harm(&b, f);
        let mut d = b.start(false);
        d.latch.note_hole(Hole {
            generation: 0,
            first,
            last,
            next: f + 1,
        });
        d.run();
        d.wait(10);
        d.wait(600);
        d.assert_no_loss();
        assert!(d.latch.holes().is_empty() && d.latch.unreadable_holes().is_empty());
    }
}

#[test]
fn an_io_error_never_makes_a_loss() {
    for kept in EACH {
        let b = base("io-error", kept);
        let (f, lost) = b.segments[2];
        b.zero(f);
        let mut d = b.start(false);
        d.read(false);
        let name = d.b.path(f);
        let name = name.file_name().unwrap().to_str().unwrap();
        d.b.fs.fail_opens(Some(name));
        for _ in 0..8 {
            d.run();
            d.wait(600);
        }
        d.assert_no_loss();
        assert_eq!(d.latch.unreadable_holes(), [f].into());
        d.b.fs.fail_opens(None);
        d.b.fs.fail_reads(Some(name));
        for _ in 0..8 {
            d.wait(600);
        }
        d.assert_no_loss();
        d.b.fs.fail_reads(None);
        d.wait(600);
        d.assert_no_loss();
        d.wait(10);
        assert_eq!(d.b.lost(), [lost], "{kept:?}: two looks after the errors");
    }
}

#[test]
fn a_look_that_may_be_the_page_caches_makes_no_loss() {
    let b = base("cache", Kept::Unlisted);
    b.zero(b.segments[2].0);
    let mut d = b.start(false);
    d.read(false);
    d.b.fs.without_cache_drop(true);
    for _ in 0..4 {
        d.run();
        d.wait(600);
    }
    d.assert_no_loss();
}

#[test]
fn a_segment_that_comes_back_before_the_second_look_is_withdrawn() {
    for kept in EACH {
        let b = base("comes-back", kept);
        let (f, _) = b.segments[2];
        let bytes = b.remove(f);
        let mut d = b.start(false);
        d.read(false);
        d.run();
        d.b.put(f, &bytes);
        d.wait(10);
        d.wait(600);
        d.assert_no_loss();
        assert_eq!(d.quarantines(), 0);
        assert!(d.latch.holes().is_empty() && d.latch.unreadable_holes().is_empty());
    }
}

#[test]
fn two_looks_that_differ_record_nothing() {
    for kept in EACH {
        let b = base("differ", kept);
        let (f, lost) = b.segments[2];
        let bytes = b.remove(f);
        let mut d = b.start(false);
        d.read(false);
        d.run();
        // Back, but without a body.
        d.b.put(f, &bytes[..HEADER_LEN]);
        d.wait(10);
        d.assert_no_loss();
        d.wait(9);
        d.assert_no_loss();
        d.wait(1);
        assert_eq!(d.b.lost(), [lost], "the later look counts as the first");
    }
}

#[test]
fn an_empty_log_directory_makes_no_loss() {
    for kept in EACH {
        let b = base("empty-dir", kept);
        let mut d = b.start(false);
        let (f, (first, last)) = b.segments[2];
        d.latch.note_hole(Hole {
            generation: 0,
            first,
            last,
            next: f + 1,
        });
        let log = d.b.dir.join(LOG_DIR);
        for p in b.fs.paths().into_iter().filter(|p| p.starts_with(&log)) {
            d.b.fs.remove_file(&p).unwrap();
        }
        for _ in 0..5 {
            d.run();
            d.wait(600);
        }
        d.assert_no_loss();
        assert_eq!(d.latch.unreadable_holes(), [f].into());
    }
}

#[test]
fn a_segment_waiting_for_its_seal_is_never_examined() {
    let b = base("on-way", Kept::Unlisted);
    let (f, lost) = b.segments[2];
    b.zero(f);
    let mut d = b.start(false);
    d.read(false);
    d.way.lock().unwrap().as_mut().unwrap().insert(f);
    for _ in 0..5 {
        d.run();
        d.wait(600);
    }
    d.assert_no_loss();
    d.way.lock().unwrap().as_mut().unwrap().remove(&f);
    d.wait(600);
    d.wait(10);
    assert_eq!(d.b.lost(), [lost]);
}

#[test]
fn the_active_segment_is_never_examined() {
    let b = base("active", Kept::Unlisted);
    let mut d = b.start(false);
    d.b.fs.poke(&b.path(b.mark), HEADER_LEN + 8, &[0xa5; 8]);
    d.read(false);
    assert_eq!(d.latch.found().len(), 1, "a reader finds the damage");
    for _ in 0..4 {
        d.run();
        d.wait(600);
    }
    assert_eq!(d.b.lost(), []);
}

#[test]
fn a_store_that_cannot_write_examines_nothing() {
    let b = base("read-only", Kept::Listed);
    b.zero(b.segments[2].0);
    let mut d = b.start(false);
    d.read(false);
    *d.way.lock().unwrap() = None;
    for _ in 0..4 {
        d.run();
        d.wait(600);
    }
    d.assert_no_loss();
    assert_eq!(d.quarantines(), 0);
}

/// A loss of a compacted file covers no hole above a present segment.
#[test]
fn a_hole_under_an_abandoned_file_loss_is_still_examined() {
    let b = base("abandoned", Kept::Compacted);
    let (f, lost) = b.segments[1];
    b.zero(f);
    let slot = b.slot();
    let mut dr = slot.wait().unwrap();
    let c = dr.appender().catalogue();
    let of = |e: &&kvik_files::catalogue::FileEntry| e.description.kind == kind::COMPACTED;
    let files: Vec<_> = c.live().filter(of).map(|e| e.description.clone()).collect();
    for d in &files {
        let (first, last) = d.range.unwrap();
        let loss = LostRange {
            identity: first,
            first,
            last,
            file_id: d.file_id,
            offset: 0,
            length: 1,
            cause: kvik_log::manifest::LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
            positions: Some(1),
        };
        dr.append(Body::LostRange(loss), 11).unwrap();
    }
    drop(dr);
    let before = b.lost().len();
    let mut d = b.start(false);
    for f in &files {
        d.latch
            .mark_damaged((f.generation, f.file_id), "gone".into());
    }
    d.latch.note_hole(Hole {
        generation: 0,
        first: lost.0,
        last: lost.1,
        next: f + 1,
    });
    d.run();
    d.wait(10);
    for _ in 0..4 {
        d.wait(600);
    }
    let new = &d.b.records()[before..];
    assert_eq!(new.len(), 1);
    assert_eq!((new[0].file_id, new[0].positions), (f, None));
}

#[test]
fn a_damaged_unlisted_segment_with_no_hole_is_recorded_too() {
    let b = base("middle", Kept::Unlisted);
    let (f, _) = b.segments[0];
    let bytes = b.fs.read(&b.path(f)).unwrap();
    let id = b.id(f);
    let s = scan(&bytes, &id, ScanLimit::End).unwrap();
    assert!(s.batches.len() > 1, "the definitions and the readings");
    let c = &s.batches[0].commit;
    let lost = (c.first_sequence, c.last_sequence);
    let at = s.batches[0].offset as usize;
    b.fs.poke(&b.path(f), at + 8, &[0xa5; 8]);
    let mut d = b.start(false);
    d.read(false);
    assert!(d.latch.holes().is_empty());
    d.run();
    assert_eq!(d.b.lost(), []);
    d.wait(10);
    assert_eq!(d.b.lost(), [lost]);
    assert_eq!(d.b.records()[0].offset, at as u64);
    d.b.clock.advance(Duration::from_secs(600));
    assert_eq!(d.e.holes.next(), Next::Idle, "not read again");
    d.wait(600);
    assert_eq!(d.b.lost().len(), 1);
    assert!(d.latch.unreadable_holes().is_empty());
}

#[test]
fn the_lowest_segment_gone_or_zeroed_is_recorded_from_the_first_position() {
    for kept in EACH {
        for seeded in [true, false] {
            for gone in [true, false] {
                let b = base("lowest", kept);
                let (f, lost) = b.segments[0];
                if gone {
                    b.remove(f);
                } else {
                    b.zero(f);
                }
                let mut d = b.start(false);
                d.read(seeded);
                d.run();
                d.wait(10);
                assert_eq!(lost.0, 1);
                assert_eq!(d.b.lost(), [lost], "{kept:?} {seeded} {gone}");
            }
        }
    }
}

#[test]
fn a_hole_above_a_loss_of_compacted_files_is_owed_from_the_next_position() {
    let b = base("partly-served", Kept::Compacted);
    let (f, _) = b.segments[1];
    let (g, lost) = b.segments[3];
    b.remove(f);
    b.remove(g);
    let mut d = b.start(false);
    d.latch.note_hole(Hole {
        generation: 0,
        first: b.segments[1].1.0,
        last: lost.1,
        next: g + 1,
    });
    d.run();
    d.wait(10);
    d.wait(600);
    // The segments between are read whole; only what no file holds is lost.
    assert_eq!(d.b.lost(), [lost]);
}

#[test]
fn an_append_that_fails_leaves_the_loss_shown_until_the_file_is_back() {
    let b = base("append-fails", Kept::Unlisted);
    let (f, _) = b.segments[2];
    let bytes = b.remove(f);
    let mut d = b.start(false);
    d.read(false);
    d.run();
    d.b.fs
        .fail_nth(FaultOp::Write, MANIFEST, 0, std::io::ErrorKind::Other);
    d.wait(10);
    assert_eq!(d.b.lost(), []);
    assert_eq!(d.latch.found().len(), 1);
    d.b.put(f, &bytes);
    d.wait(600);
    d.assert_no_loss();
}
