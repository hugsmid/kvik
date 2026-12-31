//! Series directories written while the file was lost lack its rows: none is used once it is back (Q-12881).

use kvik_log::directory::{self, Family};
use kvik_log::fs::FaultOp;

use super::super::super::replay::{await_series_directory, replay};
use super::super::start::link_and_replace;
use super::*;

/// A [`lost`] store whose only series directory was written by a run that read no row of the lost file.
fn folded_without(name: &str) -> Lost {
    let mut l = lost(name);
    l.w.shutdown().unwrap();
    directory::void_series(&l.r.fs, &l.r.dir).unwrap();
    l.w = open_with(&l.r, &l.source);
    assert!(!l.w.stats().ingest.start_seeded);
    let durable = l.w.log().as_ref().unwrap().stats().durable;
    await_series_directory(&l.r, &l.w, durable);
    l
}

fn directories(r: &Rig) -> usize {
    directory::generations(&r.fs, &r.dir, Family::Series).len()
}

/// No directory is removed from here on, so that only the marker says what they are.
fn keep_directories(r: &Rig) {
    for _ in 0..10_000 {
        r.fs.fail_nth(FaultOp::Remove, "series-", 0, std::io::ErrorKind::Other);
    }
}

#[test]
fn a_series_directory_written_while_a_file_was_lost_is_not_used_after_it_came_back() {
    let l = folded_without("back-directory");
    l.source.set(Answer::Copy);
    assert!(matches!(swap(&l.w), CopyStep::Swapped { .. }));
    let made = &l.w.made;
    assert!(made.fold.broken(), "none is written later in this run");
    l.w.shutdown().unwrap();
    assert_eq!(replay(&l.r, 0, "SEG-0"), (false, 0));
}

#[test]
fn a_kill_after_the_listing_leaves_the_series_directories_void() {
    let l = folded_without("back-directory-kill");
    l.source.set(Answer::Copy);
    keep_directories(&l.r);
    assert!(matches!(swap(&l.w), CopyStep::Swapped { .. }));
    let mut killed = on(&l.r, l.r.fs.snapshot());
    killed.power_loss();
    assert!(directories(&killed) > 0, "not removed yet");
    assert_eq!(replay(&killed, 0, "SEG-0"), (false, 0));
    l.w.shutdown().unwrap();
}

#[test]
fn a_file_listed_again_by_a_start_leaves_the_series_directories_void() {
    for killed in [false, true] {
        let l = folded_without(&format!("back-directory-start-{killed}"));
        let epoch = quarantine_epoch(&l.w, &l.f).unwrap();
        l.w.shutdown().unwrap();
        link_and_replace(&l.r, &l.f, epoch, Some(&l.plain));
        if killed {
            keep_directories(&l.r);
        }
        let w = Writer::open(&l.r.config).unwrap();
        assert!(!l.catalogue().is_lost_file(l.f.file_ref()), "listed again");
        let run = if killed {
            let mut run = on(&l.r, l.r.fs.snapshot());
            run.power_loss();
            assert!(directories(&run) > 0, "not removed yet");
            run
        } else {
            on(&l.r, l.r.fs.clone())
        };
        w.shutdown().unwrap();
        assert_eq!(replay(&run, 0, "SEG-0"), (false, 0), "killed: {killed}");
    }
}

/// The marker comes before the listing: with none, the file is not listed, by the swap nor by a start.
#[test]
fn a_file_is_not_listed_again_while_the_void_marker_cannot_be_made_durable() {
    let l = folded_without("back-directory-no-marker");
    let epoch = quarantine_epoch(&l.w, &l.f).unwrap();
    l.source.set(Answer::Copy);
    assert!(matches!(step(&l.w), CopyStep::Fetched { .. }));
    // `kvik-maint` syncs the marker too once the fold is given up, and would spend a single fault.
    let fail = |r: &Rig| {
        for _ in 0..10_000 {
            r.fs.fail_nth(FaultOp::Sync, "series.void", 0, std::io::ErrorKind::Other);
        }
    };
    fail(&l.r);
    assert!(matches!(step(&l.w), CopyStep::Waiting { .. }));
    assert!(l.catalogue().is_lost_file(l.f.file_ref()));
    l.w.shutdown().unwrap();
    let before = l.r.fs.snapshot();

    let run = on(&l.r, before);
    run.fs.remove_file(&tmp(&run, &l.f)).unwrap();
    link_and_replace(&run, &l.f, epoch, Some(&l.plain));
    fail(&run);
    let w = Writer::open(&run.config).unwrap();
    assert!(records(&run).is_lost_file(l.f.file_ref()));
    w.shutdown().unwrap();
    run.fs.restart();
    let w = Writer::open(&run.config).unwrap();
    assert!(!records(&run).is_lost_file(l.f.file_ref()));
    w.shutdown().unwrap();
}
