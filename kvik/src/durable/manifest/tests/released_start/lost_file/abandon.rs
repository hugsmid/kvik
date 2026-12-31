//! `abandon_sources` through the store: the source test on the on-disk listing (H-8), the report and the preview
//! (Q-7100, Q-7696).

use super::*;

fn abandoning(f: &FileDescription) -> RecordLost {
    RecordLost {
        abandon_sources: true,
        ..call(f)
    }
}

fn manifest_len(r: &Rig) -> usize {
    r.fs.read(&r.dir.join(kvik_log::store::MANIFEST))
        .map_or(0, |b| b.len())
}

fn file_of(f: &FileDescription) -> CompactedFile {
    call(f).file
}

/// One released input unlinked, the other recorded released and still present: no whole-file source.
fn one_input_gone(
    name: &str,
) -> (
    Rig,
    std::sync::Arc<Writer>,
    FileDescription,
    FileDescription,
) {
    let (r, gone) = released_not_unlinked(name);
    unlink(&r, &gone[..1]);
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    (r, w, f, gone[1].clone())
}

#[test]
fn abandon_changes_nothing_when_an_input_segment_is_recorded_released_and_present() {
    let (r, _) = released_not_unlinked("abandon-present");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    let got = w.record_file_lost(abandoning(&f));
    assert!(
        matches!(
            got,
            Err(RecordLostError::Refused(LostRefusal::LogHolds { .. }))
        ),
        "{got:?}"
    );
    assert_eq!(lost_and_retired(&w, &f), (false, false));
    w.shutdown().unwrap();
}

#[test]
fn the_preview_with_the_flag_and_a_source_refuses_as_the_call_does() {
    let (r, _) = released_not_unlinked("abandon-preview-source");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    let preview = w.lost_check(file_of(&f), true);
    assert!(
        matches!(preview, Err(LostRefusal::LogHolds { .. })),
        "{preview:?}"
    );
    match w.record_file_lost(abandoning(&f)) {
        Err(RecordLostError::Refused(x)) => assert_eq!(Err(x), preview),
        other => panic!("{other:?}"),
    }
    w.shutdown().unwrap();
}

#[test]
fn abandon_records_the_whole_file_and_reports_the_local_segment() {
    let (_r, w, f, kept) = one_input_gone("abandon-s1");
    let got = w.record_file_lost(call(&f));
    assert!(
        matches!(got, Err(RecordLostError::Refused(LostRefusal::LogHolds { file_id })) if file_id == kept.file_id),
        "{got:?}"
    );
    let done = w.record_file_lost(abandoning(&f)).unwrap();
    assert!(done.report.recorded, "{done:?}");
    assert_eq!(done.abandoned.segments, vec![kept.file_id]);
    assert!(done.abandoned.kept_inputs.is_empty());
    assert_eq!(lost_and_retired(&w, &f), (true, true));
    assert!(
        done.report.first.is_some() && done.report.last.is_some(),
        "the record names the file's whole range"
    );
    w.shutdown().unwrap();
}

#[test]
fn the_preview_with_the_flag_matches_the_call_and_writes_nothing() {
    let (r, w, f, kept) = one_input_gone("abandon-preview");
    let before = manifest_len(&r);
    assert!(w.lost_check(file_of(&f), false).is_err());
    let preview = w.lost_check(file_of(&f), true).unwrap();
    assert_eq!(manifest_len(&r), before, "the preview appended");
    assert_eq!(preview.segments, vec![kept.file_id]);
    let done = w.record_file_lost(abandoning(&f)).unwrap();
    assert_eq!(done.abandoned, preview);
    w.shutdown().unwrap();
}

/// Q-9341: a reader's check (what `lost-check` runs) answers as the writer's, with and without the flag.
#[test]
fn a_reader_previews_the_flag_as_the_writer_does() {
    let (r, w, f, kept) = one_input_gone("abandon-preview-reader");
    let reader =
        crate::Reader::open(crate::ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    for flag in [false, true] {
        assert_eq!(
            reader.lost_check(file_of(&f), flag),
            w.lost_check(file_of(&f), flag),
            "abandon_sources {flag}"
        );
    }
    assert_eq!(
        reader.lost_check(file_of(&f), true).unwrap().segments,
        vec![kept.file_id]
    );
    w.shutdown().unwrap();
}

/// H-5 at the crash points of the abandoning call (W0 to W3; up to 512 schedules ending after [`QUIET`] with no crash,
/// a kill on odd ones and a power loss on even ones): the next start opens sound, the file is live and not lost or lost
/// and retired, the kept segment is still present (its residence record predates the call, so only the unlink could
/// remove it), and a live file is recordable again.
#[test]
fn a_crash_at_any_file_operation_of_an_abandoning_call_keeps_h5() {
    let (r, w, f, kept) = one_input_gone("abandon-crashes");
    w.shutdown().unwrap();
    drop(w);
    let clean = r.fs.snapshot();
    let (mut lost, mut live) = (0, 0);
    let mut quiet = 0;
    for n in 0..512 {
        if quiet == QUIET {
            break;
        }
        let fs = clean.snapshot();
        let mut run = Rig {
            config: super::super::super::config_on(&fs, &r.clock, &r.dir, true),
            fs,
            clock: r.clock.clone(),
            dir: r.dir.clone(),
        };
        let w = Writer::open(&run.config).unwrap();
        run.fs.crash_after(n);
        let _ = w.record_file_lost(abandoning(&f));
        drop(w);
        quiet = if run.fs.crashed() { 0 } else { quiet + 1 };
        if n % 2 == 0 {
            run.power_loss();
        } else {
            run.fs.restart();
        }
        let w = Writer::open(&run.config).unwrap_or_else(|e| panic!("{n}: {e}"));
        sound(&w, &run);
        let (is_lost, retired) = lost_and_retired(&w, &f);
        assert_eq!(is_lost, retired, "{n}: lost {is_lost}, retired {retired}");
        let seg = run.dir.join(LOG_DIR).join(
            SegmentName {
                generation: kept.generation,
                file_id: kept.file_id,
                sealed: true,
            }
            .to_string(),
        );
        assert!(run.fs.read(&seg).is_some(), "{n}: the kept segment went");
        if is_lost {
            lost += 1;
        } else {
            let done = w
                .record_file_lost(abandoning(&f))
                .unwrap_or_else(|e| panic!("{n}: {e}"));
            assert!(done.report.recorded, "{n}: {done:?}");
            live += 1;
        }
        w.shutdown().unwrap();
    }
    assert!(lost > 0 && live > 0, "lost {lost}, live {live}");
}

#[test]
fn the_abandoning_call_then_the_executor_unlinks_the_segment_only_at_the_hold_end_and_counts_it() {
    use super::super::executor::{At, DAY, appender, drive, later, present, releaser};
    use crate::durable::release_executor::Did;
    let (r, w, f, kept) = one_input_gone("abandon-release");
    let called = r.clock.wall().0;
    let done = w.record_file_lost(abandoning(&f)).unwrap();
    assert_eq!(done.abandoned.segments, vec![kept.file_id]);
    w.shutdown().unwrap();
    drop(w);
    let short = At {
        now: called + 7 * DAY - 1,
        ..later(&r)
    };
    let mut a = appender(&r);
    let did = drive(&mut releaser(), &mut a, &r, &short);
    assert!(
        !did.iter().any(|d| matches!(d, Did::Unlinked(_))),
        "{did:?}"
    );
    assert!(present(&r, &kept));
    let bound = At {
        now: called + 7 * DAY,
        ..short
    };
    let mut rel = releaser();
    let did = drive(&mut rel, &mut a, &r, &bound);
    assert!(
        did.contains(&Did::Unlinked((kept.generation, kept.file_id))),
        "{did:?}"
    );
    assert_eq!(rel.stats().released_under_file_loss, 1);
}

#[test]
fn a_power_loss_at_any_file_operation_of_releasing_an_abandoned_segment_still_unlinks_and_counts_it()
 {
    use super::super::executor::{At, DAY, appender, drive, later, present, releaser, step_on};
    use crate::durable::release_executor::Did;
    let (r, w, f, kept) = one_input_gone("abandon-release-power");
    let called = r.clock.wall().0;
    w.record_file_lost(abandoning(&f)).unwrap();
    w.shutdown().unwrap();
    drop(w);
    let bound = At {
        now: called + 7 * DAY,
        ..later(&r)
    };
    let clean = r.fs.snapshot();
    let mut crashed = 0;
    for n in 0..64 {
        let fs = clean.snapshot();
        let mut run = Rig {
            config: super::super::super::config_on(&fs, &r.clock, &r.dir, true),
            fs,
            clock: r.clock.clone(),
            dir: r.dir.clone(),
        };
        let mut a = appender(&run);
        run.fs.crash_after(n);
        let mut rel = releaser();
        let mut failed = false;
        for _ in 0..64 {
            match step_on(&mut rel, &mut a, &run, &run.fs, &bound, &BTreeSet::new()) {
                Err(_) => {
                    failed = true;
                    break;
                }
                Ok(Did::Nothing | Did::Held(_)) => break,
                Ok(_) => {}
            }
        }
        drop(a);
        if !failed {
            break;
        }
        crashed += 1;
        run.power_loss();
        let mut a = appender(&run);
        let mut rel = releaser();
        drive(&mut rel, &mut a, &run, &bound);
        assert!(!present(&run, &kept), "{n}");
        assert!(rel.stats().released_under_file_loss <= 1, "{n}");
    }
    assert!(crashed >= 2, "{crashed}");
}
